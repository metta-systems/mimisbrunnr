//! Block device abstraction.

use crate::error::StorageError;

/// Abstraction over a block-addressable storage device.
///
/// Offsets and lengths are in **bytes**. Implementations must serialise
/// concurrent access — reads and writes are expected to be atomic at the
/// byte level (file system semantics or real disk semantics).
pub trait BlockDevice: Send + Sync {
    /// Read `buf.len()` bytes starting at `offset`.
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), StorageError>;

    /// Write `buf` starting at `offset`.
    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<(), StorageError>;

    /// Total capacity of the device in bytes.
    fn capacity(&self) -> u64;

    /// Flush all pending writes to stable storage.
    fn sync(&self) -> Result<(), StorageError>;

    /// Write `buf` at `offset` durably on its own (FUA), without flushing
    /// other writes. Returns `false`, writing nothing, when the device
    /// offers no write-through; the caller then writes and calls [`Self::sync`].
    fn write_through(&self, _offset: u64, _buf: &[u8]) -> Result<bool, StorageError> {
        Ok(false)
    }
}

/// A shared device is the device.
impl<D: BlockDevice + ?Sized> BlockDevice for std::sync::Arc<D> {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), StorageError> {
        (**self).read_at(offset, buf)
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<(), StorageError> {
        (**self).write_at(offset, buf)
    }

    fn capacity(&self) -> u64 {
        (**self).capacity()
    }

    fn sync(&self) -> Result<(), StorageError> {
        (**self).sync()
    }

    fn write_through(&self, offset: u64, buf: &[u8]) -> Result<bool, StorageError> {
        (**self).write_through(offset, buf)
    }
}
