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

use std::collections::BTreeSet;

use {
    mimisbrunnr_storage::{
        BlockDevice, BtreeKind, JournalPin, StorageError,
        region::{FieldKind, Region, RegionKey, RegionParams},
    },
    mimisbrunnr_types::ObjectId,
};

use crate::{error::IndexError, live_tree::LiveTree};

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

/// Every collection's members in order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SequenceIndex {
    keys: BTreeSet<(u64, u64, u64)>,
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
        self.keys.insert((term_id, order, oid.to_u64()));
        self.tree.touch(sequence_key(term_id, order, oid.to_u64()));
    }

    /// Remove `oid`'s key at `order` in `term_id`, read from its order slot.
    pub fn remove(&mut self, term_id: u64, order: u64, oid: ObjectId) -> bool {
        self.tree.touch(sequence_key(term_id, order, oid.to_u64()));
        self.keys.remove(&(term_id, order, oid.to_u64()))
    }

    /// The changes not yet flushed are journaled at or before `lsn`.
    pub fn note_journaled(&mut self, lsn: u64) {
        self.tree.note(lsn);
    }

    /// The journal pin over the changes not yet flushed.
    pub fn pin(&self) -> &JournalPin {
        self.tree.pin()
    }

    /// Runs in the tree's region, once read or written.
    pub fn run_count(&self) -> Option<usize> {
        self.tree.region().map(Region::run_count)
    }

    /// Members of `term_id` in order, with their orders.
    pub fn members(&mut self, term_id: u64) -> Vec<(u64, ObjectId)> {
        self.scans += 1;
        self.sequence(term_id).collect()
    }

    /// Members of `term_id` in order, with their orders, for queries; the scan count
    /// tracks the write path only.
    pub fn sequence(&self, term_id: u64) -> impl Iterator<Item = (u64, ObjectId)> + '_ {
        self.keys
            .range((term_id, 0, 0)..=(term_id, u64::MAX, u64::MAX))
            .map(|(_, order, oid)| (*order, ObjectId::from_u64(*oid)))
    }

    /// The order after the last member of `term_id`: its order plus 2²⁰.
    pub fn next_append_order(&mut self, term_id: u64) -> Option<u64> {
        self.scans += 1;
        let last = self.keys.range((term_id, 0, 0)..=(term_id, u64::MAX, u64::MAX)).next_back();
        last.map_or(Some(SEQUENCE_SPACING), |(_, order, _)| order.checked_add(SEQUENCE_SPACING))
    }

    /// Range reads so far.
    pub fn scan_count(&self) -> u64 {
        self.scans
    }

    /// Respace `term_id` at 2²⁰ intervals in its current order; returns each
    /// member's new order, so the caller rewrites the order slots.
    pub fn renumber(&mut self, term_id: u64) -> Vec<(ObjectId, u64)> {
        let members = self.members(term_id);
        let mut moved = Vec::with_capacity(members.len());
        for (index, (order, oid)) in members.into_iter().enumerate() {
            let new_order = (index as u64 + 1) * SEQUENCE_SPACING;
            self.remove(term_id, order, oid);
            self.insert(term_id, new_order, oid);
            moved.push((oid, new_order));
        }
        moved
    }

    // ---------- Persistence ----------

    /// Append the keys changed since the last flush as one run to the region
    /// at `offset` (LiveTree). Returns the entries written.
    pub fn flush_to_region<D: BlockDevice>(&mut self, device: &D, offset: u64) -> Result<usize, IndexError> {
        let params = RegionParams { kind: BtreeKind::Sequences, level: 0, region_size_log2: 18, node_seq: 0, created_lsn: 0 };
        let keys = &self.keys;
        self.tree.flush(
            device,
            offset,
            params,
            |key| Ok(keys.contains(&(key.term_id, key.order, key.oid)).then(|| vec![0u8])),
            || Ok(keys.iter().map(|(term_id, order, oid)| (sequence_key(*term_id, *order, *oid), vec![0u8])).collect::<Vec<_>>()),
        )
    }

    /// Read what [`Self::flush_to_region`] wrote; a never-written region is empty.
    pub fn load_from_region<D: BlockDevice>(device: &D, offset: u64) -> Result<Self, IndexError> {
        let mut probe = [0u8; 8];
        device.read_at(offset, &mut probe)?;
        if probe.iter().all(|&byte| byte == 0) {
            return Ok(Self::default());
        }
        let region = Region::open(device, offset, BtreeKind::Sequences)?;
        let keys = region
            .entries::<D, SequenceKey>(device)?
            .into_iter()
            .map(|(key, _)| (key.term_id, key.order, key.oid))
            .collect();
        Ok(Self { keys, scans: 0, tree: LiveTree::opened(region) })
    }
}

#[cfg(test)]
mod tests {
    use mimisbrunnr_storage::FileBlockDevice;
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn scores_encode_in_order() {
        let scores = [f32::NEG_INFINITY, -3.5, -1.0, 0.0, 0.5, 2.0, f32::INFINITY].map(encode_score);
        assert!(scores.windows(2).all(|pair| pair[0] < pair[1]));
        assert_eq!(encode_score(-0.0), encode_score(0.0));
    }

    #[test]
    fn each_flush_appends_one_run_and_a_full_region_is_rewritten_keeping_every_key() {
        let dir = TempDir::new().unwrap();
        let device = FileBlockDevice::open(&dir.path().join("sequences.img"), 1 << 20).unwrap();
        let mut index = SequenceIndex::new();
        let mut rewrites = 0;
        let mut previous_runs = 0;
        for local in 0..200u64 {
            index.insert(9, local << 20, ObjectId::from_parts(0, local));
            if local % 3 == 2 {
                index.remove(9, (local / 2) << 20, ObjectId::from_parts(0, local / 2));
            }
            index.flush_to_region(&device, 0).unwrap();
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
        assert_eq!(back.members(9), index.members(9));
    }

    #[test]
    fn renumbering_respaces_in_order_and_survives_reopen() {
        let dir = TempDir::new().unwrap();
        let device = FileBlockDevice::open(&dir.path().join("sequences.img"), 1 << 20).unwrap();
        let mut index = SequenceIndex::new();
        for (order, local) in [(5u64, 1u64), (6, 2), (7, 3)] {
            index.insert(9, order, ObjectId::from_parts(0, local));
        }
        index.insert(10, 1, ObjectId::from_parts(1, 1 << 40));
        let moved = index.renumber(9);
        assert_eq!(moved.iter().map(|(_, order)| *order).collect::<Vec<_>>(), [1 << 20, 2 << 20, 3 << 20]);
        index.flush_to_region(&device, 0).unwrap();
        let mut back = SequenceIndex::load_from_region(&device, 0).unwrap();
        assert_eq!(back.members(9), index.members(9));
        assert_eq!(back.members(10), [(1, ObjectId::from_parts(1, 1 << 40))]);
    }
}
