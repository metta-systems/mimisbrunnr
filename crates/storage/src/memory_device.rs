//! A device held in memory: a pool that lives only as long as its process
//! (ENGINE-DESIGN§2.1), and tests.

use std::sync::Mutex;

use crate::{block_device::BlockDevice, error::StorageError};

/// A zero-filled device of fixed capacity held in memory.
pub struct MemoryDevice {
    bytes: Mutex<Vec<u8>>,
}

impl MemoryDevice {
    /// A device of `capacity` zero bytes.
    pub fn new(capacity: u64) -> Self {
        Self { bytes: Mutex::new(vec![0; capacity as usize]) }
    }

    fn bytes(&self) -> std::sync::MutexGuard<'_, Vec<u8>> {
        // A panic while holding the lock leaves whole writes behind: every write copies under it.
        self.bytes.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl BlockDevice for MemoryDevice {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), StorageError> {
        let bytes = self.bytes();
        let capacity = bytes.len() as u64;
        let source = usize::try_from(offset).ok().and_then(|start| bytes.get(start..start.checked_add(buf.len())?));
        let source = source.ok_or(StorageError::OutOfBounds { offset, length: buf.len() as u64, capacity })?;
        buf.copy_from_slice(source);
        Ok(())
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<(), StorageError> {
        let mut bytes = self.bytes();
        let capacity = bytes.len() as u64;
        let target = usize::try_from(offset).ok().and_then(|start| bytes.get_mut(start..start.checked_add(buf.len())?));
        let target = target.ok_or(StorageError::OutOfBounds { offset, length: buf.len() as u64, capacity })?;
        target.copy_from_slice(buf);
        Ok(())
    }

    fn capacity(&self) -> u64 {
        self.bytes().len() as u64
    }

    fn sync(&self) -> Result<(), StorageError> {
        Ok(())
    }
}
