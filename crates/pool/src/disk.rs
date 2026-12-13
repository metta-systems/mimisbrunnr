//! Disk descriptors (POOL-DESIGN§1.1): one per disk the pool has ever added, keyed by `disk_id`,
//! in the `DiskDescriptors` tree the root list names.

use {
    bytemuck::{Pod, Zeroable},
    mimisbrunnr_storage::{
        BlockDevice, BtreeKind, NODE_PTR_COPY_SIZE, NodePtr, StorageError,
        region::{Placer, Region, RegionParams, RunEntry},
    },
    mimisbrunnr_types::{DiskId, DiskState, MediaType, StorageTier},
    static_assertions::const_assert_eq,
    std::collections::BTreeMap,
};

use crate::error::PoolError;

/// Seek-bound: reconcile sweeps it in physical order.
pub const DISK_FLAG_ROTATIONAL: u8 = 1 << 0;

/// The fixed head of a [`DiskDescriptor`], before its two `NodePtr`s.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Debug, Default, PartialEq, Eq)]
pub struct DiskDescriptorHead {
    pub disk_uuid: [u8; 16],  //  [0..16]   matches the device's Superblock.disk_uuid
    pub media_type: u8,       // [16..17]   MediaType
    pub tier: u8,             // [17..18]   StorageTier
    pub state: u8,            // [18..19]   DiskState
    pub flags: u8,            // [19..20]   DISK_FLAG_*
    pub bucket_count: u32,    // [20..24]   copy of the device's capacity in buckets
    pub read_errors: u32,     // [24..28]
    pub write_errors: u32,    // [28..32]
    pub checksum_errors: u32, // [32..36]
    pub repaired: u32,        // [36..40]
}

const_assert_eq!(core::mem::size_of::<DiskDescriptorHead>(), 40);
const_assert_eq!(core::mem::offset_of!(DiskDescriptorHead, bucket_count), 20);
const_assert_eq!(core::mem::offset_of!(DiskDescriptorHead, repaired), 36);

/// What the pool decides about one disk (POOL-DESIGN§1.1); 40 + 32 × R bytes on disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiskDescriptor {
    pub disk_uuid: [u8; 16],
    pub media_type: MediaType,
    pub tier: StorageTier,
    pub state: DiskState,
    pub flags: u8,
    pub bucket_count: u32,
    pub read_errors: u32,
    pub write_errors: u32,
    pub checksum_errors: u32,
    pub repaired: u32,
    /// The disk's bucket alloc table, `None` until it has one. TODO(ALLOCATION4).
    pub buckets_root: Option<NodePtr>,
    /// The disk's freespace LRU, `None` until it has one. TODO(ALLOCATION5).
    pub freespace_root: Option<NodePtr>,
}

impl DiskDescriptor {
    /// A descriptor for a newly added disk: no errors, no allocation roots yet.
    pub fn new(disk_uuid: [u8; 16], media_type: MediaType, tier: StorageTier, bucket_count: u32) -> Self {
        let rotational = matches!(media_type, MediaType::Hdd | MediaType::SmrHdd);
        Self {
            disk_uuid,
            media_type,
            tier,
            state: DiskState::Online,
            flags: if rotational { DISK_FLAG_ROTATIONAL } else { 0 },
            bucket_count,
            read_errors: 0,
            write_errors: 0,
            checksum_errors: 0,
            repaired: 0,
            buckets_root: None,
            freespace_root: None,
        }
    }

    /// Bytes of a descriptor whose `NodePtr`s have `replicas` copies.
    pub fn encoded_len(replicas: usize) -> usize {
        size_of::<DiskDescriptorHead>() + 2 * NODE_PTR_COPY_SIZE * replicas
    }

    /// The descriptor's bytes, its `NodePtr`s `replicas` copies wide; an absent root is zero.
    pub fn encode(&self, replicas: usize) -> Result<Vec<u8>, PoolError> {
        let head = DiskDescriptorHead {
            disk_uuid: self.disk_uuid,
            media_type: self.media_type as u8,
            tier: self.tier as u8,
            state: self.state as u8,
            flags: self.flags,
            bucket_count: self.bucket_count,
            read_errors: self.read_errors,
            write_errors: self.write_errors,
            checksum_errors: self.checksum_errors,
            repaired: self.repaired,
        };
        let mut bytes = bytemuck::bytes_of(&head).to_vec();
        for root in [&self.buckets_root, &self.freespace_root] {
            match root {
                Some(root) if root.replicas() == replicas => bytes.extend_from_slice(&root.to_bytes()),
                Some(root) => return Err(StorageError::InvalidReplicaCount { replicas: root.replicas() }.into()),
                None => bytes.resize(bytes.len() + NODE_PTR_COPY_SIZE * replicas, 0),
            }
        }
        Ok(bytes)
    }

    /// Read a descriptor of `replicas`-wide `NodePtr`s; an unknown enum value or a wrong
    /// length is a defined error.
    pub fn decode(bytes: &[u8], replicas: usize) -> Result<Self, PoolError> {
        if bytes.len() != Self::encoded_len(replicas) {
            return Err(StorageError::RegionCorrupt("disk descriptor length does not match the replica count").into());
        }
        let (head, roots) = bytes.split_at(size_of::<DiskDescriptorHead>());
        let head: DiskDescriptorHead = bytemuck::pod_read_unaligned(head);
        let (buckets, freespace) = roots.split_at(NODE_PTR_COPY_SIZE * replicas);
        let root = |encoded: &[u8]| -> Result<Option<NodePtr>, PoolError> {
            if encoded.iter().all(|&byte| byte == 0) {
                Ok(None)
            } else {
                Ok(Some(NodePtr::decode(encoded, replicas)?))
            }
        };
        Ok(Self {
            disk_uuid: head.disk_uuid,
            media_type: MediaType::from_u8(head.media_type).ok_or(PoolError::InvalidMediaType(head.media_type))?,
            tier: StorageTier::from_u8(head.tier).ok_or(PoolError::InvalidStorageTier(head.tier))?,
            state: DiskState::from_u8(head.state).ok_or(PoolError::InvalidDiskState(head.state))?,
            flags: head.flags,
            bucket_count: head.bucket_count,
            read_errors: head.read_errors,
            write_errors: head.write_errors,
            checksum_errors: head.checksum_errors,
            repaired: head.repaired,
            buckets_root: root(buckets)?,
            freespace_root: root(freespace)?,
        })
    }
}

/// Region size of the `DiskDescriptors` tree: 256 KiB.
const REGION_SIZE_LOG2: u8 = 18;

/// Every disk's descriptor by `disk_id`, with the images its region holds so a flush writes
/// only what changed.
#[derive(Clone, Debug, Default)]
pub struct DiskDescriptorSet {
    descriptors: BTreeMap<DiskId, DiskDescriptor>,
    /// Region offset and the images it holds, as last flushed or loaded.
    persisted: Option<(u64, BTreeMap<DiskId, Vec<u8>>)>,
}

impl DiskDescriptorSet {
    pub fn get(&self, disk_id: DiskId) -> Option<&DiskDescriptor> {
        self.descriptors.get(&disk_id)
    }

    pub fn get_mut(&mut self, disk_id: DiskId) -> Option<&mut DiskDescriptor> {
        self.descriptors.get_mut(&disk_id)
    }

    pub fn insert(&mut self, disk_id: DiskId, descriptor: DiskDescriptor) {
        self.descriptors.insert(disk_id, descriptor);
    }

    /// The descriptors in `disk_id` order.
    pub fn iter(&self) -> impl Iterator<Item = (DiskId, &DiskDescriptor)> {
        self.descriptors.iter().map(|(id, descriptor)| (*id, descriptor))
    }

    pub fn len(&self) -> usize {
        self.descriptors.len()
    }

    pub fn is_empty(&self) -> bool {
        self.descriptors.is_empty()
    }

    /// Write the descriptors changed since the last flush or load as one run of the set's
    /// region; a set not yet written, or a region too full for the run, writes every
    /// descriptor to a fresh region `place` allocates. Returns the descriptors written.
    pub fn flush_to_region<D: BlockDevice>(
        &mut self,
        device: &D,
        place: &mut Placer<'_>,
        replicas: usize,
    ) -> Result<usize, PoolError> {
        let records = self
            .descriptors
            .iter()
            .map(|(id, descriptor)| Ok((*id, descriptor.encode(replicas)?)))
            .collect::<Result<BTreeMap<_, _>, PoolError>>()?;
        if self.persisted.is_none() && records.is_empty() {
            return Ok(0);
        }
        if let Some((offset, persisted)) = &self.persisted {
            let offset = *offset;
            let mut changes: Vec<(DiskId, RunEntry<'_>)> = records
                .iter()
                .filter(|(key, bytes)| persisted.get(*key) != Some(*bytes))
                .map(|(key, bytes)| (*key, RunEntry::Value(bytes)))
                .collect();
            changes.extend(persisted.keys().filter(|key| !records.contains_key(*key)).map(|key| (*key, RunEntry::Whiteout)));
            changes.sort_by_key(|(key, _)| *key);
            let written = changes.len();
            if written == 0 {
                return Ok(0);
            }
            let mut region = Region::open(device, offset, BtreeKind::DiskDescriptors)?;
            match region.append_entries(device, 0, &changes) {
                Ok(()) => {
                    drop(changes);
                    self.persisted = Some((offset, records));
                    return Ok(written);
                }
                Err(StorageError::RegionFull { .. }) => {}
                Err(error) => return Err(error.into()),
            }
        }
        let entries: Vec<(DiskId, RunEntry<'_>)> = records.iter().map(|(key, bytes)| (*key, RunEntry::Value(bytes))).collect();
        let mut params = region_params();
        let (offset, created_lsn) = place(&params)?;
        params.created_lsn = created_lsn;
        let mut region = Region::create(device, offset, params, &[])?;
        region.append_entries(device, 0, &entries)?;
        let written = entries.len();
        drop(entries);
        self.persisted = Some((offset, records));
        Ok(written)
    }

    /// Load the descriptors of the region at `offset`, their `NodePtr`s `replicas` wide.
    pub fn load_from_region<D: BlockDevice>(device: &D, offset: u64, replicas: usize) -> Result<Self, PoolError> {
        let region = Region::open(device, offset, BtreeKind::DiskDescriptors)?;
        let entries = region.entries::<D, DiskId>(device)?;
        let descriptors = entries
            .iter()
            .map(|(id, bytes)| Ok((*id, DiskDescriptor::decode(bytes, replicas)?)))
            .collect::<Result<BTreeMap<_, _>, PoolError>>()?;
        let persisted = entries.into_iter().map(|(id, bytes)| (id, bytes.to_vec())).collect();
        Ok(Self { descriptors, persisted: Some((offset, persisted)) })
    }
}

fn region_params() -> RegionParams {
    RegionParams {
        kind: BtreeKind::DiskDescriptors,
        level: 0,
        region_size_log2: REGION_SIZE_LOG2,
        node_seq: 0,
        created_lsn: 0,
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        mimisbrunnr_storage::{BlockRef, FileBlockDevice, region::sequential_placer},
        tempfile::NamedTempFile,
    };

    fn descriptor(byte: u8, media_type: MediaType) -> DiskDescriptor {
        DiskDescriptor::new([byte; 16], media_type, StorageTier::Warm, 1024)
    }

    #[test]
    fn a_descriptor_is_40_plus_32_r_bytes_at_the_pinned_offsets() {
        let mut disk = descriptor(7, MediaType::Hdd);
        disk.state = DiskState::Draining;
        disk.checksum_errors = 3;
        disk.buckets_root = Some(NodePtr::new(&[BlockRef::new(0, 9, 1, 2)]).unwrap());
        let bytes = disk.encode(1).unwrap();
        assert_eq!(bytes.len(), 72);
        assert_eq!(&bytes[0..16], &[7; 16]);
        assert_eq!((bytes[16], bytes[17], bytes[18], bytes[19]), (3, 1, 1, DISK_FLAG_ROTATIONAL));
        assert_eq!(&bytes[20..24], &1024u32.to_le_bytes());
        assert_eq!(&bytes[32..36], &3u32.to_le_bytes());
        assert_eq!(&bytes[56..72], &[0; 16], "no freespace root yet");
        assert_eq!(DiskDescriptor::decode(&bytes, 1).unwrap(), disk);
        assert_eq!(DiskDescriptor::encoded_len(3), 136);
        let mut unknown = bytes.clone();
        unknown[16] = 6;
        assert!(matches!(DiskDescriptor::decode(&unknown, 1), Err(PoolError::InvalidMediaType(6))));
        assert!(DiskDescriptor::decode(&bytes, 2).is_err(), "length disagrees with R");
    }

    #[test]
    fn twenty_descriptors_round_trip_and_a_change_appends_one_entry() {
        let file = NamedTempFile::new().unwrap();
        let device = FileBlockDevice::open(file.path(), 4 << 20).unwrap();
        let mut set = DiskDescriptorSet::default();
        for disk_id in 0..20 {
            set.insert(disk_id, descriptor(disk_id as u8, MediaType::SdEmmc));
        }
        let mut place = sequential_placer(0);
        assert_eq!(set.flush_to_region(&device, &mut place, 1).unwrap(), 20);
        set.get_mut(4).unwrap().tier = StorageTier::Cold;
        assert_eq!(set.flush_to_region(&device, &mut place, 1).unwrap(), 1, "only the changed disk");
        let back = DiskDescriptorSet::load_from_region(&device, 0, 1).unwrap();
        assert_eq!(back.len(), 20);
        assert_eq!(back.get(4).unwrap().tier, StorageTier::Cold);
        assert_eq!(back.get(19).unwrap().media_type, MediaType::SdEmmc);
    }
}
