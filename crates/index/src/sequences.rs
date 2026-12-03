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
        BlockDevice, BtreeKind, StorageError,
        region::{FieldKind, Region, RegionKey, RegionParams, RunEntry},
    },
    mimisbrunnr_types::ObjectId,
};

use crate::error::IndexError;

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
}

impl SequenceIndex {
    pub fn new() -> Self {
        Self::default()
    }

    /// Place `oid` at `order` in collection `term_id`.
    pub fn insert(&mut self, term_id: u64, order: u64, oid: ObjectId) {
        self.keys.insert((term_id, order, oid.to_u64()));
    }

    /// Remove `oid`'s key at `order` in `term_id`, read from its order slot.
    pub fn remove(&mut self, term_id: u64, order: u64, oid: ObjectId) -> bool {
        self.keys.remove(&(term_id, order, oid.to_u64()))
    }

    /// Members of `term_id` in order, with their orders.
    pub fn members(&mut self, term_id: u64) -> Vec<(u64, ObjectId)> {
        self.scans += 1;
        self.keys
            .range((term_id, 0, 0)..=(term_id, u64::MAX, u64::MAX))
            .map(|(_, order, oid)| (*order, ObjectId::from_u64(*oid)))
            .collect()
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
            self.keys.remove(&(term_id, order, oid.to_u64()));
            self.keys.insert((term_id, new_order, oid.to_u64()));
            moved.push((oid, new_order));
        }
        moved
    }

    // ---------- Persistence ----------

    /// Write every key as the region at `offset`, replacing what was there.
    pub fn flush_to_region<D: BlockDevice>(&self, device: &D, offset: u64) -> Result<(), IndexError> {
        let run: Vec<(SequenceKey, RunEntry<'_>)> = self
            .keys
            .iter()
            .map(|(term_id, order, oid)| {
                (SequenceKey { term_id: *term_id, order: *order, oid: *oid, snapshot: 0 }, RunEntry::Value(&[0u8]))
            })
            .collect();
        let params = RegionParams { kind: BtreeKind::Sequences, level: 0, region_size_log2: 18, node_seq: 0, created_lsn: 0 };
        let mut region = Region::create_in_place(device, offset, params, &[])?;
        region.append_entries(device, 0, &run)?;
        Ok(())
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
        Ok(Self { keys, scans: 0 })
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
