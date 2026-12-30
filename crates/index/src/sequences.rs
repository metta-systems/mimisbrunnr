//! Sequences tree (INDEX-DESIGN§3.3): the order of ordered and ranked
//! collections. Membership stays in postings; each member's place is its
//! forward entry's order slot, and this tree holds `(term_id, order, oid)` so
//! a collection scans in order.
//!
//! Ordered collections take sparse positions — appending the last plus 2²⁰,
//! inserting the midpoint, renumbering at 2²⁰ spacing when neighbours touch;
//! ranked collections take the order-preserving encoding of an `f32` score.
//!
//! One key shape serves both flavours, `(term_id, order, oid, snapshot)` with
//! an empty value; the INDEX-DESIGN§3.3 text gives the two flavours different
//! key shapes in one tree (open as INDEX-D5).

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use {
    mimisbrunnr_storage::{
        BlockDevice, BtreeKind, JournalPin, NodePtr, StorageError,
        region::{FieldKind, Placer, RefCheck, RegionKey, RegionParams},
    },
    mimisbrunnr_types::ObjectId,
};

use crate::{
    error::IndexError,
    live_tree::{LiveTree, TreeRegions},
};

/// Spacing between ordered positions after appending or renumbering.
pub const SEQUENCE_SPACING: u64 = 1 << 20;

/// A Sequences tree key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct SequenceKey {
    pub term_id: u64,
    pub order: u64,
    pub oid: u64,
    pub snapshot: u32,
}

impl RegionKey for SequenceKey {
    const FIELDS: &'static [FieldKind] = &[FieldKind::Unsigned; 4];
    fn field_values(&self, out: &mut [u64]) {
        out.copy_from_slice(&[self.term_id, self.order, self.oid, u64::from(self.snapshot)]);
    }
    fn from_field_values(fields: &[u64]) -> Result<Self, StorageError> {
        let snapshot = u32::try_from(fields[3]).map_err(|_| StorageError::RegionCorrupt("snapshot out of range"))?;
        Ok(Self { term_id: fields[0], order: fields[1], oid: fields[2], snapshot })
    }
}

/// The order-preserving encoding of a ranked score: the sign bit flipped for
/// positives, every bit flipped for negatives, zero-extended.
pub fn encode_score(score: f32) -> u64 {
    let bits = if score == 0.0 { 0 } else { score.to_bits() };
    u64::from(if bits >> 31 == 0 { bits ^ (1 << 31) } else { !bits })
}

/// Every collection's members in order: the tree on the device, read through it, and the
/// keys added or removed since its last flush.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SequenceIndex {
    /// `(term_id, order, oid)` → whether the key is present, for the keys changed since
    /// the last flush.
    changed: BTreeMap<(u64, u64, u64), bool>,
    /// Range reads so far: what moving or removing one member must not do.
    scans: u64,
    tree: LiveTree<SequenceKey>,
}

fn sequence_key(term_id: u64, order: u64, oid: u64) -> SequenceKey {
    SequenceKey { term_id, order, oid, snapshot: 0 }
}

impl SequenceIndex {
    pub fn new() -> Self {
        Self::default()
    }

    /// Place `oid` at `order` in collection `term_id`.
    pub fn insert(&mut self, term_id: u64, order: u64, oid: ObjectId) {
        self.changed.insert((term_id, order, oid.to_u64()), true);
        self.tree.touch(sequence_key(term_id, order, oid.to_u64()));
    }

    /// Remove `oid`'s key at `order` in `term_id`, read from its order slot. Returns
    /// whether it was there.
    pub fn remove(&mut self, term_id: u64, order: u64, oid: ObjectId) -> Result<bool, IndexError> {
        let key = (term_id, order, oid.to_u64());
        let present = match self.changed.get(&key) {
            Some(present) => *present,
            None => self.tree.read(&sequence_key(term_id, order, oid.to_u64()))?.is_some(),
        };
        self.changed.insert(key, false);
        self.tree.touch(sequence_key(term_id, order, oid.to_u64()));
        Ok(present)
    }

    /// The changes not yet flushed are journaled at or before `lsn`.
    pub fn note_journaled(&mut self, lsn: u64) {
        self.tree.note(lsn);
    }

    /// The journal pin over the changes not yet flushed.
    pub fn pin(&self) -> &JournalPin {
        self.tree.pin()
    }

    /// Blocks the tree's regions hold so far.
    pub fn region_blocks(&self) -> u64 {
        self.tree.region_blocks()
    }

    /// Where the tree lies, once read or written.
    pub fn regions(&self) -> Option<TreeRegions> {
        self.tree.regions()
    }

    /// Runs in the tree's leaves, once read or written.
    pub fn run_count(&self) -> Option<usize> {
        self.tree.run_count()
    }

    /// Members of `term_id` in order, with their orders.
    pub fn members(&mut self, term_id: u64) -> Result<Vec<(u64, ObjectId)>, IndexError> {
        self.scans += 1;
        self.sequence(term_id)
    }

    /// Members of `term_id` in order, with their orders, for queries; the scan count
    /// tracks the write path only.
    pub fn sequence(&self, term_id: u64) -> Result<Vec<(u64, ObjectId)>, IndexError> {
        let (start, end) = (sequence_key(term_id, 0, 0), sequence_key(term_id, u64::MAX, u64::MAX));
        let mut keys: BTreeSet<(u64, u64)> =
            self.tree.read_range(&start, &SequenceKey { snapshot: u32::MAX, ..end })?.into_iter().map(|(key, _)| (key.order, key.oid)).collect();
        for (&(_, order, oid), &present) in self.changed.range((term_id, 0, 0)..=(term_id, u64::MAX, u64::MAX)) {
            if present {
                keys.insert((order, oid));
            } else {
                keys.remove(&(order, oid));
            }
        }
        Ok(keys.into_iter().map(|(order, oid)| (order, ObjectId::from_u64(oid))).collect())
    }

    /// The order after the last member of `term_id`: its order plus 2²⁰.
    // shortcut: reads the whole collection; a backward scan from its end reads one block.
    pub fn next_append_order(&mut self, term_id: u64) -> Result<Option<u64>, IndexError> {
        self.scans += 1;
        let last = self.sequence(term_id)?.last().map(|(order, _)| *order);
        Ok(last.map_or(Some(SEQUENCE_SPACING), |order| order.checked_add(SEQUENCE_SPACING)))
    }

    /// Range reads so far.
    pub fn scan_count(&self) -> u64 {
        self.scans
    }

    /// Respace `term_id` at 2²⁰ intervals in its current order; returns each
    /// member's new order, so the caller rewrites the order slots.
    pub fn renumber(&mut self, term_id: u64) -> Result<Vec<(ObjectId, u64)>, IndexError> {
        let members = self.members(term_id)?;
        let mut moved = Vec::with_capacity(members.len());
        for (index, (order, oid)) in members.into_iter().enumerate() {
            let new_order = (index as u64 + 1) * SEQUENCE_SPACING;
            self.remove(term_id, order, oid)?;
            self.insert(term_id, new_order, oid);
            moved.push((oid, new_order));
        }
        Ok(moved)
    }

    // ---------- Persistence ----------

    /// Record the keys changed since the last flush in the tree, a leaf without room moving to
    /// regions `place` allocates (LiveTree). Returns the entries written.
    pub fn flush_to_region(&mut self, device: &Arc<dyn BlockDevice>, place: &mut Placer<'_>) -> Result<usize, IndexError> {
        let params = RegionParams { kind: BtreeKind::Sequences, level: 0, region_size_log2: 18, node_seq: 0, created_lsn: 0 };
        let changed = &self.changed;
        let written = self.tree.flush(
            device,
            place,
            params,
            |key| Ok(changed.get(&(key.term_id, key.order, key.oid)).is_some_and(|present| *present).then(|| vec![0u8])),
            |tree| {
                let mut keys: BTreeSet<SequenceKey> = tree.read_all()?.into_iter().map(|(key, _)| key).collect();
                for (&(term_id, order, oid), &present) in changed {
                    let key = sequence_key(term_id, order, oid);
                    if present {
                        keys.insert(key);
                    } else {
                        keys.remove(&key);
                    }
                }
                Ok::<_, IndexError>(keys.into_iter().map(|key| (key, vec![0u8])).collect())
            },
        )?;
        self.changed.clear();
        Ok(written)
    }

    /// Open the tree `root` names on `device`, its pointers passing `check`, as the root
    /// committed at `committed_lsn` left it, through which its keys are read. No key is read.
    pub fn load_from_tree(
        device: &Arc<dyn BlockDevice>,
        check: &RefCheck<'_>,
        root: &NodePtr,
        committed_lsn: u64,
    ) -> Result<Self, IndexError> {
        let tree = LiveTree::open(device, check, root, BtreeKind::Sequences, committed_lsn)?;
        Ok(Self { changed: BTreeMap::new(), scans: 0, tree })
    }
}

#[cfg(test)]
mod tests {
    use mimisbrunnr_storage::{
        FileBlockDevice,
        region::{bare_check, bare_pointer, placer_at},
    };
    use tempfile::TempDir;

    use super::*;

    impl SequenceIndex {
        /// Load the tree whose root is at byte `offset` of a bare device.
        fn load_from_region(device: &Arc<dyn BlockDevice>, offset: u64) -> Result<Self, IndexError> {
            Self::load_from_tree(device, &bare_check, &bare_pointer(offset)?, u64::MAX)
        }
    }

    #[test]
    fn scores_encode_in_order() {
        let scores = [f32::NEG_INFINITY, -3.5, -1.0, 0.0, 0.5, 2.0, f32::INFINITY].map(encode_score);
        assert!(scores.windows(2).all(|pair| pair[0] < pair[1]));
        assert_eq!(encode_score(-0.0), encode_score(0.0));
    }

    #[test]
    fn each_flush_appends_one_run_and_a_full_region_is_rewritten_keeping_every_key() {
        let dir = TempDir::new().unwrap();
        let device: Arc<dyn BlockDevice> = Arc::new(FileBlockDevice::open(&dir.path().join("sequences.img"), 1 << 20).unwrap());
        let mut index = SequenceIndex::new();
        let mut rewrites = 0;
        let mut previous_runs = 0;
        for local in 0..200u64 {
            index.insert(9, local << 20, ObjectId::from_parts(0, local));
            if local % 3 == 2 {
                assert!(index.remove(9, (local / 2) << 20, ObjectId::from_parts(0, local / 2)).unwrap());
            }
            index.flush_to_region(&device, &mut placer_at(0)).unwrap();
            let runs = index.run_count().unwrap();
            if runs < previous_runs {
                rewrites += 1;
                assert_eq!(runs, 1, "a full region is rewritten as one run");
            } else if local > 0 {
                assert_eq!(runs, previous_runs + 1, "one run per flush");
            }
            previous_runs = runs;
        }
        assert!(rewrites > 0, "200 flushes overflow a 256 KiB region");
        let mut back = SequenceIndex::load_from_region(&device, 0).unwrap();
        assert_eq!(back.members(9).unwrap(), index.members(9).unwrap());
        assert!(back.changed.is_empty(), "nothing read at load");
    }

    #[test]
    fn renumbering_respaces_in_order_and_survives_reopen() {
        let dir = TempDir::new().unwrap();
        let device: Arc<dyn BlockDevice> = Arc::new(FileBlockDevice::open(&dir.path().join("sequences.img"), 1 << 20).unwrap());
        let mut index = SequenceIndex::new();
        for (order, local) in [(5u64, 1u64), (6, 2), (7, 3)] {
            index.insert(9, order, ObjectId::from_parts(0, local));
        }
        index.insert(10, 1, ObjectId::from_parts(1, 1 << 40));
        let moved = index.renumber(9).unwrap();
        assert_eq!(moved.iter().map(|(_, order)| *order).collect::<Vec<_>>(), [1 << 20, 2 << 20, 3 << 20]);
        index.flush_to_region(&device, &mut placer_at(0)).unwrap();
        let mut back = SequenceIndex::load_from_region(&device, 0).unwrap();
        assert_eq!(back.members(9).unwrap(), index.members(9).unwrap());
        assert_eq!(back.members(10).unwrap(), [(1, ObjectId::from_parts(1, 1 << 40))]);
        // A change after reopen overlays the tree until the next flush.
        assert!(back.remove(9, 2 << 20, ObjectId::from_parts(0, 2)).unwrap());
        assert!(!back.remove(9, 2 << 20, ObjectId::from_parts(0, 2)).unwrap(), "already gone");
        assert_eq!(back.members(9).unwrap().len(), 2);
    }
}
