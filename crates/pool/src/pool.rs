//! `PoolStateRoot` — the pool-wide scalars in one 4 KiB block. The disk descriptors live in
//! their own tree ([`crate::DiskDescriptorSet`]).
// TODO(POOL3): the `PoolStateRecord` in the `PoolState` tree the root list names replaces it.

use {
    bytemuck::{Pod, Zeroable},
    log::trace,
    mimisbrunnr_storage::{BLOCK_PREAMBLE_MAGIC_BLOCK, BLOCK_SIZE, BlockDevice, BlockHeader, BlockKind, checksum64},
    static_assertions::const_assert_eq,
};

use crate::error::PoolError;

/// Total byte size of [`PoolStateRoot`] (= 4 KiB block).
pub const POOL_STATE_ROOT_SIZE: usize = BLOCK_SIZE;

// header (32) + disk_count (4) + cluster_node_count (4) + reserved (4052) + crc (4) = 4096.
const POOL_STATE_ROOT_RESERVED: usize = 4052;

const POOL_STATE_ROOT_CRC_OFFSET: usize = POOL_STATE_ROOT_SIZE - 4; // 4092

/// Format-version slot for [`PoolStateRoot`]'s `BlockHeader`.
const POOL_STATE_ROOT_FORMAT_VERSION: u16 = 1;

/// 4 KiB on-disk pool state block.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Debug)]
pub struct PoolStateRoot {
    pub header: BlockHeader,        // [0..32]    kind = PoolStateRoot
    pub disk_count: u32,            // [32..36]
    pub cluster_node_count: u32,    // [36..40]
    pub _reserved: [u8; POOL_STATE_ROOT_RESERVED], // [40..4092]
    pub crc: u32,                   // [4092..4096]   low 32 bits of checksum64 of bytes [0..4092]
}

const_assert_eq!(core::mem::size_of::<PoolStateRoot>(), POOL_STATE_ROOT_SIZE);

impl PoolStateRoot {
    /// Build a zero-initialised `PoolStateRoot` block with header populated.
    /// The CRC is **not** computed by this constructor — call
    /// [`Self::recompute_crc`] before persisting.
    pub fn new_blank() -> Self {
        let mut out: Self = bytemuck::Zeroable::zeroed();
        out.header = BlockHeader::new(
            BlockKind::PoolStateRoot,
            POOL_STATE_ROOT_FORMAT_VERSION,
            (POOL_STATE_ROOT_SIZE - core::mem::size_of::<BlockHeader>() - 4) as u32,
        );
        out
    }

    /// Recompute and store the trailing checksum (low 32 bits of `checksum64`) over bytes `[0..4092]`.
    pub fn recompute_crc(&mut self) {
        self.crc = 0;
        let crc = checksum64(&bytemuck::bytes_of(self)[..POOL_STATE_ROOT_CRC_OFFSET]) as u32;
        self.crc = crc;
    }

    /// Validate the trailing CRC.
    pub fn verify_crc(&self) -> Result<(), PoolError> {
        let expected = self.crc;
        let mut copy = *self;
        copy.crc = 0;
        let actual = checksum64(&bytemuck::bytes_of(&copy)[..POOL_STATE_ROOT_CRC_OFFSET]) as u32;
        if expected == actual {
            Ok(())
        } else {
            Err(PoolError::CrcMismatch { expected, actual })
        }
    }

    /// Validate the block header's magic and kind.
    fn validate_header(&self) -> Result<(), PoolError> {
        let magic = self.header.pre.magic;
        if magic != BLOCK_PREAMBLE_MAGIC_BLOCK {
            return Err(PoolError::InvalidPayload(format!(
                "bad block preamble magic: {magic:?}"
            )));
        }
        let kind_raw = self.header.pre.kind;
        if kind_raw != BlockKind::PoolStateRoot as u16 {
            return Err(PoolError::InvalidBlockKind(kind_raw));
        }
        Ok(())
    }

    /// Persist this block to `device` at byte `offset`. Recomputes the CRC.
    pub fn write(&mut self, device: &dyn BlockDevice, offset: u64) -> Result<(), PoolError> {
        trace!("PoolStateRoot::write offset={offset}");
        self.recompute_crc();
        device.write_at(offset, bytemuck::bytes_of(self))?;
        Ok(())
    }

    /// Read a `PoolStateRoot` from `device` at byte `offset`. Validates the
    /// block header magic, kind, and trailing CRC.
    pub fn read(device: &dyn BlockDevice, offset: u64) -> Result<Self, PoolError> {
        trace!("PoolStateRoot::read offset={offset}");
        let buf = mimisbrunnr_storage::read_aligned(device, offset, POOL_STATE_ROOT_SIZE)?;
        let psr: Self = *bytemuck::try_from_bytes(bytemuck::cast_slice(&buf))
            .map_err(|e| PoolError::InvalidPayload(format!("pod cast failed: {e}")))?;
        psr.validate_header()?;
        psr.verify_crc()?;
        Ok(psr)
    }
}

#[cfg(test)]
mod tests {
    use {super::*, mimisbrunnr_storage::FileBlockDevice, tempfile::NamedTempFile};

    #[test]
    fn read_write_through_block_device() {
        let tmp = NamedTempFile::new().unwrap();
        let dev = FileBlockDevice::open(tmp.path(), 1 << 20).unwrap();
        let mut psr = PoolStateRoot::new_blank();
        psr.disk_count = 2;
        psr.cluster_node_count = 1;
        psr.write(&dev, 0).unwrap();
        let back = PoolStateRoot::read(&dev, 0).unwrap();
        assert_eq!((back.disk_count, back.cluster_node_count), (2, 1));
    }

    #[test]
    fn corrupt_crc_rejected() {
        let tmp = NamedTempFile::new().unwrap();
        let dev = FileBlockDevice::open(tmp.path(), 1 << 20).unwrap();
        let mut psr = PoolStateRoot::new_blank();
        psr.write(&dev, 0).unwrap();
        let mut buf = vec![0u8; POOL_STATE_ROOT_SIZE];
        dev.read_at(0, &mut buf).unwrap();
        buf[40] ^= 0xFF;
        dev.write_at(0, &buf).unwrap();
        assert!(matches!(PoolStateRoot::read(&dev, 0), Err(PoolError::CrcMismatch { .. })));
    }

    #[test]
    fn wrong_block_kind_rejected() {
        let tmp = NamedTempFile::new().unwrap();
        let dev = FileBlockDevice::open(tmp.path(), 1 << 20).unwrap();
        let mut psr = PoolStateRoot::new_blank();
        psr.write(&dev, 0).unwrap();
        let mut buf = vec![0u8; POOL_STATE_ROOT_SIZE];
        dev.read_at(0, &mut buf).unwrap();
        buf[4] = BlockKind::ZoneMap as u8; // pre.kind low byte
        buf[5] = 0;
        buf[POOL_STATE_ROOT_CRC_OFFSET..].copy_from_slice(&[0; 4]);
        let new_crc = checksum64(&buf[..POOL_STATE_ROOT_CRC_OFFSET]) as u32;
        buf[POOL_STATE_ROOT_CRC_OFFSET..].copy_from_slice(&new_crc.to_le_bytes());
        dev.write_at(0, &buf).unwrap();
        assert!(matches!(PoolStateRoot::read(&dev, 0), Err(PoolError::InvalidBlockKind(_))));
    }
}
