//! Backpointers — METADATA-DESIGN§2.2.
//!
//! The reverse mapping from a physical location to every owner that names
//! it powers copygc, evacuation, scrub, resilver and cluster reconcile. The
//! owner is part of the key, so a location deduplicated across objects has
//! one backpointer per owner, and the key orders by
//! `(disk_id, bucket_no, sector_offset, owner_kind, owner_key)`:
//! a bucket-prefix scan returns every owner of every location in the bucket.

use {
    bytemuck::{Pod, Zeroable},
    mimisbrunnr_storage::{
        BlockDevice, BtreeKind, StorageError,
        region::{FieldKind, Placer, Region, RegionKey, RegionParams, RunEntry},
    },
    static_assertions::const_assert_eq,
    std::{
        collections::{BTreeMap, btree_map},
        ops::RangeInclusive,
    },
};

use crate::error::MetaError;

// ---------------- OwnerKind (u8) ----------------

/// What kind of owner a backpointer names (METADATA-DESIGN§2.2).
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum OwnerKind {
    /// `owner_key` = `ObjectId` (u64 LE) ‖ the plaintext offset the chunk
    /// starts at in that object (u64 LE), 0 for an `Extent` locator.
    Chunk = 0,
    /// `owner_key` = `(BtreeKind, level, min_key prefix)`.
    BtreeNode = 1,
    /// `owner_key` = small-object block id (BLOB-DESIGN "Small-object blocks").
    PackedBlock = 2,
    /// `owner_key` = `(oid, end_offset)` of a chunk being fetched in verified
    /// groups (CLUSTER-DESIGN§3.1).
    Staging = 3,
}

impl OwnerKind {
    /// Decode the on-disk discriminant.
    pub const fn from_u8(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Chunk),
            1 => Some(Self::BtreeNode),
            2 => Some(Self::PackedBlock),
            3 => Some(Self::Staging),
            _ => None,
        }
    }
}

// ---------------- BackpointerKey (32 B) ----------------

/// A physical location and one owner of it (METADATA-DESIGN§2.2).
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Debug, Default)]
pub struct BackpointerKey {
    /// `[0..2]`
    pub disk_id: u16,
    /// `[2..4]` 4 KiB units within the bucket.
    pub sector_offset: u16,
    /// `[4..8]`
    pub bucket_no: u32,
    /// `[8..9]` [`OwnerKind`].
    pub owner_kind: u8,
    /// `[9..16]`
    pub _pad: [u8; 7],
    /// `[16..32]` the owning key, interpreted per `owner_kind`; trailing
    /// bytes a kind does not use are zero.
    pub owner_key: [u8; 16],
}

const_assert_eq!(core::mem::size_of::<BackpointerKey>(), 32);

impl BackpointerKey {
    /// The key of `owner_kind`/`owner_key`'s backpointer to a location.
    pub const fn new(
        disk_id: u16,
        bucket_no: u32,
        sector_offset: u16,
        owner_kind: OwnerKind,
        owner_key: [u8; 16],
    ) -> Self {
        Self { disk_id, sector_offset, bucket_no, owner_kind: owner_kind as u8, _pad: [0; 7], owner_key }
    }

    /// A chunk owner: object `oid`'s chunk starting at `start_offset`.
    pub fn chunk(disk_id: u16, bucket_no: u32, sector_offset: u16, oid: u64, start_offset: u64) -> Self {
        let mut owner_key = [0u8; 16];
        owner_key[..8].copy_from_slice(&oid.to_le_bytes());
        owner_key[8..].copy_from_slice(&start_offset.to_le_bytes());
        Self::new(disk_id, bucket_no, sector_offset, OwnerKind::Chunk, owner_key)
    }

    /// The owner kind; an unassigned discriminant is an error.
    pub fn owner_kind(&self) -> Result<OwnerKind, MetaError> {
        OwnerKind::from_u8(self.owner_kind).ok_or(MetaError::InvalidOwnerKind(self.owner_kind))
    }

    /// The key's sort order.
    fn order(&self) -> (u16, u32, u16, u8, [u8; 16]) {
        (self.disk_id, self.bucket_no, self.sector_offset, self.owner_kind, self.owner_key)
    }

    /// Every key of one location: all owners of `(disk_id, bucket_no, sector_offset)`.
    fn location_range(disk_id: u16, bucket_no: u32, sector_offset: u16) -> RangeInclusive<Self> {
        let first = Self { disk_id, sector_offset, bucket_no, owner_kind: 0, _pad: [0; 7], owner_key: [0; 16] };
        let last = Self { owner_kind: u8::MAX, owner_key: [u8::MAX; 16], ..first };
        first..=last
    }
}

impl PartialEq for BackpointerKey {
    fn eq(&self, other: &Self) -> bool {
        self.order() == other.order()
    }
}

impl Eq for BackpointerKey {}

impl PartialOrd for BackpointerKey {
    fn partial_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for BackpointerKey {
    fn cmp(&self, other: &Self) -> core::cmp::Ordering {
        self.order().cmp(&other.order())
    }
}

impl core::hash::Hash for BackpointerKey {
    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
        self.order().hash(state);
    }
}

impl RegionKey for BackpointerKey {
    /// `(disk_id, bucket_no, sector_offset, owner_kind)` unsigned, then the
    /// owner key as two big-endian halves, so it compares byte-wise.
    const FIELDS: &'static [FieldKind] = &[
        FieldKind::Unsigned,
        FieldKind::Unsigned,
        FieldKind::Unsigned,
        FieldKind::Unsigned,
        FieldKind::BigEndianBytes,
        FieldKind::BigEndianBytes,
    ];

    fn field_values(&self, out: &mut [u64]) {
        out[0] = u64::from(self.disk_id);
        out[1] = u64::from(self.bucket_no);
        out[2] = u64::from(self.sector_offset);
        out[3] = u64::from(self.owner_kind);
        out[4] = u64::from_be_bytes(self.owner_key[..8].try_into().expect("8 bytes"));
        out[5] = u64::from_be_bytes(self.owner_key[8..].try_into().expect("8 bytes"));
    }

    fn from_field_values(fields: &[u64]) -> Result<Self, StorageError> {
        let out_of_range = |_| StorageError::RegionCorrupt("backpointer key field out of range");
        let mut owner_key = [0u8; 16];
        owner_key[..8].copy_from_slice(&fields[4].to_be_bytes());
        owner_key[8..].copy_from_slice(&fields[5].to_be_bytes());
        Ok(Self {
            disk_id: u16::try_from(fields[0]).map_err(out_of_range)?,
            bucket_no: u32::try_from(fields[1]).map_err(out_of_range)?,
            sector_offset: u16::try_from(fields[2]).map_err(out_of_range)?,
            owner_kind: u8::try_from(fields[3]).map_err(out_of_range)?,
            _pad: [0; 7],
            owner_key,
        })
    }
}

// ---------------- BackpointerValue (8 B) ----------------

/// Value stored under a [`BackpointerKey`] (METADATA-DESIGN§2.2).
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Debug, Default, PartialEq, Eq)]
pub struct BackpointerValue {
    /// `[0..3]` u24 LE: extent length in 4 KiB sectors.
    pub length_sectors: [u8; 3],
    /// `[3..4]`
    pub _pad: u8,
    /// `[4..8]` bucket generation at insertion time.
    pub bucket_gen: u32,
}

const_assert_eq!(core::mem::size_of::<BackpointerValue>(), 8);

/// Size in bytes of [`BackpointerValue`].
pub const BACKPOINTER_VALUE_SIZE: usize = 8;

/// Largest extent a backpointer records, in 4 KiB sectors (u24).
pub const BACKPOINTER_MAX_SECTORS: u32 = (1 << 24) - 1;

impl BackpointerValue {
    /// A value for an extent of `length_sectors` in a bucket of generation
    /// `bucket_gen`; a length above [`BACKPOINTER_MAX_SECTORS`] is an error.
    pub fn new(length_sectors: u32, bucket_gen: u32) -> Result<Self, MetaError> {
        if length_sectors > BACKPOINTER_MAX_SECTORS {
            return Err(MetaError::ExtentTooLong(length_sectors));
        }
        let bytes = length_sectors.to_le_bytes();
        Ok(Self { length_sectors: [bytes[0], bytes[1], bytes[2]], _pad: 0, bucket_gen })
    }

    /// Extent length in 4 KiB sectors.
    pub fn length_sectors(&self) -> u32 {
        let [low, middle, high] = self.length_sectors;
        u32::from_le_bytes([low, middle, high, 0])
    }
}

// ---------------- BackpointerTable ----------------

/// In-memory mirror of the global backpointer tree, persisted as one region
/// of [`BtreeKind::Backpointer`].
#[derive(Debug, Default)]
pub struct BackpointerTable {
    entries: BTreeMap<BackpointerKey, BackpointerValue>,
}

/// 256 KiB region size in bytes (the spec's 18-bit `region_size_log2`).
pub const BACKPOINTER_TABLE_REGION_SIZE: u64 = 256 * 1024;
const REGION_SIZE_LOG2: u8 = 18;

impl BackpointerTable {
    /// Empty table.
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert (or overwrite) the backpointer under `key`.
    pub fn insert(&mut self, key: BackpointerKey, value: BackpointerValue) {
        self.entries.insert(key, value);
    }

    /// Remove the backpointer under `key`. Returns the removed value.
    pub fn remove(&mut self, key: &BackpointerKey) -> Option<BackpointerValue> {
        self.entries.remove(key)
    }

    /// Look up a single backpointer.
    pub fn get(&self, key: &BackpointerKey) -> Option<&BackpointerValue> {
        self.entries.get(key)
    }

    /// Number of entries.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// `true` if the table is empty.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Every entry in key order.
    pub fn iter(&self) -> btree_map::Iter<'_, BackpointerKey, BackpointerValue> {
        self.entries.iter()
    }

    /// Every owner of one location; the location may be freed only when
    /// this is empty (SNAPSHOTS-DESIGN§1.6, "References").
    pub fn owners_of(
        &self,
        disk_id: u16,
        bucket_no: u32,
        sector_offset: u16,
    ) -> btree_map::Range<'_, BackpointerKey, BackpointerValue> {
        self.entries.range(BackpointerKey::location_range(disk_id, bucket_no, sector_offset))
    }

    /// The bucket-prefix scan: every owner of every location in
    /// `(disk_id, bucket_no)`.
    pub fn range_in_bucket(
        &self,
        disk_id: u16,
        bucket_no: u32,
    ) -> btree_map::Range<'_, BackpointerKey, BackpointerValue> {
        let first = *BackpointerKey::location_range(disk_id, bucket_no, 0).start();
        let last = *BackpointerKey::location_range(disk_id, bucket_no, u16::MAX).end();
        self.entries.range(first..=last)
    }

    /// The bucket-prefix scan over the bucket's current owners: a backpointer whose `bucket_gen`
    /// is not the bucket's `resident_generation` (`None` for a bucket without one) is stale and
    /// skipped (ALLOCATION-DESIGN§1.3).
    pub fn current_in_bucket(
        &self,
        disk_id: u16,
        bucket_no: u32,
        resident_generation: Option<u32>,
    ) -> impl Iterator<Item = (&BackpointerKey, &BackpointerValue)> {
        self.range_in_bucket(disk_id, bucket_no).filter(move |(_, value)| Some(value.bucket_gen) == resident_generation)
    }

    /// Every backpointer on one disk (disk evacuation).
    pub fn range_on_disk(&self, disk_id: u16) -> btree_map::Range<'_, BackpointerKey, BackpointerValue> {
        let first = *BackpointerKey::location_range(disk_id, 0, 0).start();
        let last = *BackpointerKey::location_range(disk_id, u32::MAX, u16::MAX).end();
        self.entries.range(first..=last)
    }

    /// Write the table as a fresh region `place` allocates.
    pub fn flush_to_region<D: BlockDevice>(&self, device: &D, place: &mut Placer<'_>) -> Result<(), MetaError> {
        let mut params = region_params();
        let (offset, created_lsn) = place(&params)?;
        params.created_lsn = created_lsn;
        let mut region = Region::create(device, offset, params, &[])?;
        let entries: Vec<(BackpointerKey, RunEntry<'_>)> = self
            .entries
            .iter()
            .map(|(key, value)| (*key, RunEntry::Value(bytemuck::bytes_of(value))))
            .collect();
        region.append_entries(device, 0, &entries)?;
        Ok(())
    }

    /// Read the table from the region at byte `offset`; a never-written
    /// (all-zero) region is an empty table.
    pub fn load_from_region<D: BlockDevice>(device: &D, offset: u64) -> Result<Self, MetaError> {
        let mut probe = [0u8; 8];
        device.read_at(offset, &mut probe)?;
        if probe.iter().all(|&byte| byte == 0) {
            return Ok(Self::default());
        }
        let region = Region::open(device, offset, BtreeKind::Backpointer)?;
        let mut entries = BTreeMap::new();
        for (key, value) in region.entries::<D, BackpointerKey>(device)? {
            key.owner_kind()?;
            let value = *bytemuck::try_from_bytes::<BackpointerValue>(&value)
                .map_err(|_| MetaError::BufferTooSmall { needed: BACKPOINTER_VALUE_SIZE, got: value.len() })?;
            entries.insert(key, value);
        }
        Ok(Self { entries })
    }
}

fn region_params() -> RegionParams {
    RegionParams {
        kind: BtreeKind::Backpointer,
        level: 0,
        region_size_log2: REGION_SIZE_LOG2,
        node_seq: 0,
        created_lsn: 0,
    }
}

#[cfg(test)]
mod tests {
    use {super::*, mimisbrunnr_storage::FileBlockDevice, tempfile::TempDir};

    fn fresh_device() -> (TempDir, FileBlockDevice) {
        let dir = TempDir::new().unwrap();
        let dev = FileBlockDevice::open(&dir.path().join("backpointer_table.bin"), 1 << 20).unwrap();
        (dir, dev)
    }

    fn value(length_sectors: u32) -> BackpointerValue {
        BackpointerValue::new(length_sectors, 1).unwrap()
    }

    #[test]
    fn layout_matches_the_spec() {
        let key = BackpointerKey::chunk(0x0102, 0x0304_0506, 0x0708, 0x1111, 0x2222);
        let bytes = bytemuck::bytes_of(&key);
        assert_eq!(bytes.len(), 32);
        assert_eq!(&bytes[0..2], &0x0102u16.to_le_bytes());
        assert_eq!(&bytes[2..4], &0x0708u16.to_le_bytes());
        assert_eq!(&bytes[4..8], &0x0304_0506u32.to_le_bytes());
        assert_eq!(bytes[8], OwnerKind::Chunk as u8);
        assert_eq!(&bytes[9..16], &[0; 7]);
        assert_eq!(&bytes[16..24], &0x1111u64.to_le_bytes());
        assert_eq!(&bytes[24..32], &0x2222u64.to_le_bytes());
        let value = BackpointerValue::new(0x01_0203, 0xdead_beef).unwrap();
        assert_eq!(bytemuck::bytes_of(&value), &[0x03, 0x02, 0x01, 0, 0xef, 0xbe, 0xad, 0xde]);
    }

    #[test]
    fn owner_kind_discriminants_are_pinned() {
        let kinds = [OwnerKind::Chunk, OwnerKind::BtreeNode, OwnerKind::PackedBlock, OwnerKind::Staging];
        for (value, kind) in kinds.into_iter().enumerate() {
            assert_eq!(kind as u8, value as u8);
            assert_eq!(OwnerKind::from_u8(value as u8), Some(kind));
        }
        assert_eq!(OwnerKind::from_u8(4), None);
    }

    #[test]
    fn a_256_mib_extent_round_trips_its_length_and_longer_ones_are_refused() {
        // 256 MiB in 4 KiB sectors no longer fits the old u16 field.
        let sectors = 256 * 1024 * 1024 / 4096;
        assert_eq!(sectors, 65_536);
        let (_dir, dev) = fresh_device();
        let mut table = BackpointerTable::new();
        let key = BackpointerKey::chunk(1, 9, 0, 42, 0);
        table.insert(key, value(sectors));
        table.flush_to_region(&dev, &mut mimisbrunnr_storage::region::placer_at(0)).unwrap();
        let back = BackpointerTable::load_from_region(&dev, 0).unwrap();
        assert_eq!(back.get(&key).unwrap().length_sectors(), sectors);
        assert!(matches!(
            BackpointerValue::new(BACKPOINTER_MAX_SECTORS + 1, 1),
            Err(MetaError::ExtentTooLong(_))
        ));
    }

    #[test]
    fn a_location_named_by_three_objects_has_three_backpointers_until_the_last_goes() {
        let mut table = BackpointerTable::new();
        let owners: Vec<BackpointerKey> = [10u64, 20, 30].iter().map(|oid| BackpointerKey::chunk(1, 5, 3, *oid, 0)).collect();
        for key in &owners {
            table.insert(*key, value(8));
        }
        assert_eq!(table.owners_of(1, 5, 3).count(), 3);
        table.remove(&owners[0]);
        table.remove(&owners[2]);
        // Still named: not free.
        assert_eq!(table.owners_of(1, 5, 3).map(|(key, _)| *key).collect::<Vec<_>>(), vec![owners[1]]);
        table.remove(&owners[1]);
        assert_eq!(table.owners_of(1, 5, 3).count(), 0);
    }

    #[test]
    fn a_bucket_prefix_scan_returns_exactly_that_buckets_backpointers_one_per_owner() {
        let (_dir, dev) = fresh_device();
        let mut table = BackpointerTable::new();
        for disk in 0u16..3 {
            for bucket in 0u32..4 {
                for sector in [0u16, 1, u16::MAX] {
                    for oid in [1u64, 2] {
                        table.insert(BackpointerKey::chunk(disk, bucket, sector, oid, 0), value(1));
                    }
                }
            }
        }
        let mut node_owner = [0u8; 16];
        node_owner[0] = 7;
        table.insert(BackpointerKey::new(1, 2, 1, OwnerKind::BtreeNode, node_owner), value(64));
        table.flush_to_region(&dev, &mut mimisbrunnr_storage::region::placer_at(0)).unwrap();
        let back = BackpointerTable::load_from_region(&dev, 0).unwrap();
        assert_eq!(back.len(), table.len());

        let scan: Vec<BackpointerKey> = back.range_in_bucket(1, 2).map(|(key, _)| *key).collect();
        assert_eq!(scan.len(), 3 * 2 + 1);
        assert!(scan.iter().all(|key| key.disk_id == 1 && key.bucket_no == 2));
        assert!(scan.windows(2).all(|pair| pair[0] < pair[1]));
        // Owners of one location sort together, chunk owners before the node.
        let at_sector_one: Vec<OwnerKind> = back.owners_of(1, 2, 1).map(|(key, _)| key.owner_kind().unwrap()).collect();
        assert_eq!(at_sector_one, [OwnerKind::Chunk, OwnerKind::Chunk, OwnerKind::BtreeNode]);
        assert_eq!(back.range_on_disk(2).count(), 4 * 3 * 2);
    }

    #[test]
    fn a_bucket_scan_skips_backpointers_from_an_earlier_generation_of_the_bucket() {
        let mut table = BackpointerTable::new();
        let earlier = BackpointerKey::chunk(1, 2, 0, 10, 0);
        let current = BackpointerKey::chunk(1, 2, 4, 20, 0);
        table.insert(earlier, BackpointerValue::new(4, 6).unwrap());
        table.insert(current, BackpointerValue::new(4, 7).unwrap());
        let scan: Vec<BackpointerKey> = table.current_in_bucket(1, 2, Some(7)).map(|(key, _)| *key).collect();
        assert_eq!(scan, [current], "the generation-6 backpointer is stale");
        assert_eq!(table.range_in_bucket(1, 2).count(), 2, "skipped, not dropped");
        assert_eq!(table.current_in_bucket(1, 2, None).count(), 0, "a bucket without a generation owns nothing");
    }

    #[test]
    fn owner_keys_compare_byte_wise() {
        // 0x01 in the first byte sorts after 0xff in the last.
        let mut low = [0u8; 16];
        low[15] = 0xff;
        let mut high = [0u8; 16];
        high[0] = 0x01;
        let (dir, dev) = fresh_device();
        let _keep = dir;
        let mut table = BackpointerTable::new();
        table.insert(BackpointerKey::new(0, 0, 0, OwnerKind::PackedBlock, high), value(1));
        table.insert(BackpointerKey::new(0, 0, 0, OwnerKind::PackedBlock, low), value(2));
        table.flush_to_region(&dev, &mut mimisbrunnr_storage::region::placer_at(0)).unwrap();
        let back = BackpointerTable::load_from_region(&dev, 0).unwrap();
        let order: Vec<[u8; 16]> = back.iter().map(|(key, _)| key.owner_key).collect();
        assert_eq!(order, [low, high]);
    }

    #[test]
    fn malformed_regions_are_defined_errors() {
        let (_dir, dev) = fresh_device();
        let mut region = Region::create_in_place(&dev, 0, region_params(), &[]).unwrap();
        let key = BackpointerKey::chunk(1, 2, 3, 4, 0);
        region.append_entries(&dev, 0, &[(key, RunEntry::Value(&[0u8; 5]))]).unwrap();
        assert!(matches!(
            BackpointerTable::load_from_region(&dev, 0),
            Err(MetaError::BufferTooSmall { needed: BACKPOINTER_VALUE_SIZE, got: 5 })
        ));

        let (_dir, dev) = fresh_device();
        let mut region = Region::create_in_place(&dev, 0, region_params(), &[]).unwrap();
        let bad = BackpointerKey { owner_kind: 9, ..key };
        region.append_entries(&dev, 0, &[(bad, RunEntry::Value(bytemuck::bytes_of(&value(1))))]).unwrap();
        assert!(matches!(BackpointerTable::load_from_region(&dev, 0), Err(MetaError::InvalidOwnerKind(9))));

        let (_dir, dev) = fresh_device();
        let mut objects = crate::ObjectTable::new();
        objects.insert(1, crate::ObjectRecord::new());
        objects.flush_to_region(&dev, &mut mimisbrunnr_storage::region::placer_at(0)).unwrap();
        assert!(matches!(
            BackpointerTable::load_from_region(&dev, 0),
            Err(MetaError::Storage(StorageError::RegionKindMismatch { expected, actual }))
                if expected == BtreeKind::Backpointer as u16 && actual == BtreeKind::ObjectTable as u16
        ));
    }
}
