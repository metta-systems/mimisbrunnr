//! Superblock — ENGINE-DESIGN§1.1.
//!
//! Three redundant copies are written at byte offsets `0`, `4096`, and
//! `device_capacity - 4096`. A copy is valid when its preamble, full magic,
//! checksum and geometry hold; of the valid copies, the one whose checkpoint
//! hint is newest wins.

use {
    bytemuck::{Pod, Zeroable},
    log::trace,
    mimisbrunnr_types::{DiskId, NodeId},
    static_assertions::const_assert_eq,
};

use crate::{
    addressing::MAX_BUCKET_SIZE_LOG2,
    block::{BLOCK_SIZE, BLOCK_SIZE_LOG2},
    block_device::BlockDevice,
    checksum::checksum64,
    error::StorageError,
    pod::{read_aligned, view},
    preamble::{Preamble, Structure},
    root_pointer::BlockRef,
};

/// `"MIMISBRUNNR\0\0\0\0\0"` full magic, for device probing (ENGINE-DESIGN§1.1).
pub const SUPERBLOCK_MAGIC_FULL: [u8; 16] = *b"MIMISBRUNNR\0\0\0\0\0";

/// Slots in `Superblock.journal_buckets`.
pub const JOURNAL_BUCKETS_MAX: usize = 256;

/// Where the newest `Checkpoint` entry was when the superblock was written (ENGINE-DESIGN§1.1).
/// All zero names no checkpoint.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Debug, Default, Eq, PartialEq)]
pub struct CheckpointHint {
    /// LSN of the `Checkpoint` entry; its jset's seq is `lsn >> 16` (JOURNAL-DESIGN§1.2).
    pub lsn: u64, // [0..8]
    /// Index into `journal_buckets` of the bucket holding the jset.
    pub journal_index: u16, // [8..10]
    /// Sector of the jset within that bucket.
    pub sector: u16, // [10..12]
    pub _reserved: u32, // [12..16]
}

const_assert_eq!(core::mem::size_of::<CheckpointHint>(), 16);

/// 4 KiB superblock, layout version 1 (ENGINE-DESIGN§1.1).
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Debug)]
pub struct Superblock {
    pub pre: Preamble,                                  // [0..8]     "MIMR", version 1, kind 0
    pub magic_full: [u8; 16],                           // [8..24]
    pub fs_uuid: [u8; 16],                              // [24..40]   pool-wide
    pub disk_uuid: [u8; 16],                            // [40..56]   this device
    pub node_id: u16,                                   // [56..58]
    pub disk_id: u16,                                   // [58..60]
    pub block_size_log2: u8,                            // [60..61]
    pub bucket_size_log2: u8,                           // [61..62]
    pub _pad0: [u8; 2],                                 // [62..64]
    pub device_capacity: u64,                           // [64..72]
    pub creation_timestamp_ns: i64,                     // [72..80]
    pub first_usable_bucket: u32,                       // [80..84]
    pub _pad1: u32,                                     // [84..88]
    pub checkpoint_hint: CheckpointHint,                // [88..104]
    pub encryption_keyid: [u8; 16],                     // [104..120]
    pub fs_format_version: u32,                         // [120..124]
    pub fs_min_on_disk: u32,                            // [124..128]
    pub compat_features: u64,                           // [128..136]
    pub ro_compat_features: u64,                        // [136..144]
    pub incompat_features: u64,                         // [144..152]
    pub downgrade_log_ref: BlockRef,                    // [152..168]
    pub journal_bucket_count: u16,                      // [168..170] 0 = no journal on this disk
    pub _pad2: [u8; 6],                                 // [170..176]
    pub journal_buckets: [u32; JOURNAL_BUCKETS_MAX],    // [176..1200] in journal order
    pub _reserved: [u8; 2888],                          // [1200..4088]
    pub checksum: u64,                                  // [4088..4096] of the block, this field zeroed
}

const_assert_eq!(core::mem::size_of::<Superblock>(), 4096);
const_assert_eq!(core::mem::offset_of!(Superblock, disk_uuid), 40);
const_assert_eq!(core::mem::offset_of!(Superblock, device_capacity), 64);
const_assert_eq!(core::mem::offset_of!(Superblock, first_usable_bucket), 80);
const_assert_eq!(core::mem::offset_of!(Superblock, checkpoint_hint), 88);
const_assert_eq!(core::mem::offset_of!(Superblock, encryption_keyid), 104);
const_assert_eq!(core::mem::offset_of!(Superblock, downgrade_log_ref), 152);
const_assert_eq!(core::mem::offset_of!(Superblock, journal_bucket_count), 168);
const_assert_eq!(core::mem::offset_of!(Superblock, journal_buckets), 176);
const_assert_eq!(core::mem::offset_of!(Superblock, checksum), 4088);

/// What [`Superblock::format`] writes besides the device's own capacity.
#[derive(Clone, Copy, Debug)]
pub struct SuperblockIdentity<'a> {
    pub fs_uuid: [u8; 16],
    pub disk_uuid: [u8; 16],
    pub node_id: NodeId,
    pub disk_id: DiskId,
    pub bucket_size_log2: u8,
    pub first_usable_bucket: u32,
    pub journal_buckets: &'a [u32],
    pub format_version: u32,
}

impl Superblock {
    /// The journal's buckets on this disk, in journal order (JOURNAL-DESIGN§1.1).
    pub fn journal_buckets(&self) -> &[u32] {
        &self.journal_buckets[..(self.journal_bucket_count as usize).min(JOURNAL_BUCKETS_MAX)]
    }

    /// The node that owns the pool.
    pub fn node_id(&self) -> NodeId {
        self.node_id
    }

    /// The disk's id within the pool.
    pub fn disk_id(&self) -> DiskId {
        self.disk_id
    }

    /// Recompute and store the checksum over the block with its slot zeroed.
    pub fn recompute_checksum(&mut self) {
        self.checksum = 0;
        self.checksum = checksum64(bytemuck::bytes_of(self));
    }

    /// Check the stored checksum.
    pub fn verify_checksum(&self) -> Result<(), StorageError> {
        let mut copy = *self;
        copy.checksum = 0;
        let actual = checksum64(bytemuck::bytes_of(&copy));
        if actual == self.checksum {
            Ok(())
        } else {
            Err(StorageError::ChecksumMismatch { expected: self.checksum, actual })
        }
    }

    /// The byte offsets of the 3 copies on a device of `capacity` bytes (ENGINE-DESIGN§1).
    pub fn copy_offsets(capacity: u64) -> [u64; 3] {
        [0, BLOCK_SIZE as u64, capacity - BLOCK_SIZE as u64]
    }

    /// Format a fresh device: write the same superblock, with no checkpoint hint, to all 3
    /// copies.
    pub fn format(device: &dyn BlockDevice, identity: SuperblockIdentity<'_>) -> Result<Self, StorageError> {
        if identity.journal_buckets.len() > JOURNAL_BUCKETS_MAX {
            return Err(StorageError::JournalBucketListTooLong(identity.journal_buckets.len()));
        }
        let capacity = device.capacity();
        if capacity < (BLOCK_SIZE as u64) * 3 {
            return Err(StorageError::DeviceTooSmall { need: (BLOCK_SIZE as u64) * 3, have: capacity });
        }
        let mut superblock: Self = Zeroable::zeroed();
        superblock.pre = Preamble::new(Structure::Superblock);
        superblock.magic_full = SUPERBLOCK_MAGIC_FULL;
        superblock.fs_uuid = identity.fs_uuid;
        superblock.disk_uuid = identity.disk_uuid;
        superblock.node_id = identity.node_id;
        superblock.disk_id = identity.disk_id;
        superblock.block_size_log2 = BLOCK_SIZE_LOG2;
        superblock.bucket_size_log2 = identity.bucket_size_log2;
        superblock.device_capacity = capacity;
        superblock.first_usable_bucket = identity.first_usable_bucket;
        superblock.fs_format_version = identity.format_version;
        superblock.fs_min_on_disk = identity.format_version;
        superblock.journal_bucket_count = identity.journal_buckets.len() as u16;
        superblock.journal_buckets[..identity.journal_buckets.len()].copy_from_slice(identity.journal_buckets);
        superblock.write_copies(device)?;
        Ok(superblock)
    }

    /// Open a formatted device: the valid copy with the newest checkpoint hint.
    pub fn open(device: &dyn BlockDevice) -> Result<Self, StorageError> {
        let capacity = device.capacity();
        if capacity < (BLOCK_SIZE as u64) * 3 {
            return Err(StorageError::DeviceTooSmall { need: (BLOCK_SIZE as u64) * 3, have: capacity });
        }
        let mut best: Option<Superblock> = None;
        for offset in Self::copy_offsets(capacity) {
            let Ok(block) = read_aligned(device, offset, BLOCK_SIZE) else {
                continue;
            };
            let Ok(&superblock) = view::<Superblock>(bytemuck::cast_slice(&block)) else {
                continue;
            };
            if !matches!(Preamble::identify(bytemuck::cast_slice(&block)), Ok(Structure::Superblock))
                || superblock.magic_full != SUPERBLOCK_MAGIC_FULL
            {
                trace!("superblock copy@{offset} bad magic");
                continue;
            }
            if superblock.verify_checksum().is_err() {
                trace!("superblock copy@{offset} checksum fail");
                continue;
            }
            // Bucket-relative offsets assume a bucket of at least one block and at most
            // 2^MAX_BUCKET_SIZE_LOG2 bytes (ENGINE-DESIGN§1.2).
            if superblock.block_size_log2 != BLOCK_SIZE_LOG2
                || !(BLOCK_SIZE_LOG2..=MAX_BUCKET_SIZE_LOG2).contains(&superblock.bucket_size_log2)
            {
                trace!("superblock copy@{offset} geometry out of range");
                continue;
            }
            if best.is_none_or(|best| superblock.checkpoint_hint.lsn > best.checkpoint_hint.lsn) {
                best = Some(superblock);
            }
        }
        best.ok_or(StorageError::NoValidSuperblock)
    }

    /// Record `hint` and write all 3 copies (ENGINE-DESIGN§1.2: on clean unmount and when the
    /// journal bucket list changes).
    pub fn write_hint(&mut self, device: &dyn BlockDevice, hint: CheckpointHint) -> Result<(), StorageError> {
        self.checkpoint_hint = hint;
        self.write_copies(device)
    }

    fn write_copies(&mut self, device: &dyn BlockDevice) -> Result<(), StorageError> {
        self.recompute_checksum();
        let bytes = bytemuck::bytes_of(self);
        for offset in Self::copy_offsets(device.capacity()) {
            device.write_at(offset, bytes)?;
        }
        device.sync()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use {super::*, crate::file_device::FileBlockDevice, tempfile::NamedTempFile};

    fn identity(journal_buckets: &[u32]) -> SuperblockIdentity<'_> {
        SuperblockIdentity {
            fs_uuid: [0xAB; 16],
            disk_uuid: [0xCD; 16],
            node_id: 1,
            disk_id: 2,
            bucket_size_log2: 20,
            first_usable_bucket: 1,
            journal_buckets,
            format_version: 1,
        }
    }

    fn formatted() -> (NamedTempFile, FileBlockDevice, Superblock) {
        let tmp = NamedTempFile::new().unwrap();
        let dev = FileBlockDevice::open(tmp.path(), 1 << 20).unwrap();
        let superblock = Superblock::format(&dev, identity(&[1, 2, 3])).unwrap();
        (tmp, dev, superblock)
    }

    #[test]
    fn format_open_round_trips_identity_geometry_and_journal() {
        let (_tmp, dev, _) = formatted();
        let opened = Superblock::open(&dev).unwrap();
        assert_eq!(opened.journal_buckets(), [1, 2, 3]);
        assert_eq!((opened.node_id(), opened.disk_id()), (1, 2));
        assert_eq!((opened.fs_uuid, opened.disk_uuid), ([0xAB; 16], [0xCD; 16]));
        assert_eq!((opened.bucket_size_log2, opened.first_usable_bucket), (20, 1));
        assert_eq!(opened.checkpoint_hint, CheckpointHint::default());
        let preamble = opened.pre;
        assert_eq!(preamble, Preamble::new(Structure::Superblock));
    }

    #[test]
    fn a_journal_bucket_list_too_long_is_refused() {
        let (_tmp, dev, _) = formatted();
        let too_many = vec![1u32; JOURNAL_BUCKETS_MAX + 1];
        assert!(matches!(
            Superblock::format(&dev, identity(&too_many)),
            Err(StorageError::JournalBucketListTooLong(257))
        ));
    }

    #[test]
    fn the_newest_hint_wins_and_a_corrupt_copy_is_skipped() {
        let (_tmp, dev, mut superblock) = formatted();
        let mut older = superblock;
        superblock.write_hint(&dev, CheckpointHint { lsn: 7 << 16, journal_index: 1, sector: 3, _reserved: 0 }).unwrap();
        // An older copy at offset 4096 loses to the newer ones.
        older.checkpoint_hint.lsn = 5 << 16;
        older.recompute_checksum();
        dev.write_at(BLOCK_SIZE as u64, bytemuck::bytes_of(&older)).unwrap();
        assert_eq!(Superblock::open(&dev).unwrap().checkpoint_hint.lsn, 7 << 16);

        // A flipped byte in the first copy leaves the others.
        let mut block = vec![0u8; BLOCK_SIZE];
        dev.read_at(0, &mut block).unwrap();
        block[100] ^= 0xFF;
        dev.write_at(0, &block).unwrap();
        let opened = Superblock::open(&dev).unwrap();
        assert_eq!((opened.checkpoint_hint.journal_index, opened.checkpoint_hint.sector), (1, 3));
    }

    #[test]
    fn open_garbage_device_fails() {
        let tmp = NamedTempFile::new().unwrap();
        let dev = FileBlockDevice::open(tmp.path(), 1 << 20).unwrap();
        assert!(matches!(Superblock::open(&dev), Err(StorageError::NoValidSuperblock)));
    }

    #[test]
    fn a_bucket_size_out_of_range_is_refused_at_open() {
        let (_tmp, dev, mut superblock) = formatted();
        for bad_log2 in [64u8, MAX_BUCKET_SIZE_LOG2 + 1, BLOCK_SIZE_LOG2 - 1] {
            superblock.bucket_size_log2 = bad_log2;
            superblock.write_copies(&dev).unwrap();
            assert!(matches!(Superblock::open(&dev), Err(StorageError::NoValidSuperblock)));
        }
    }
}
