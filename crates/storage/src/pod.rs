//! On-disk structs borrowed in place from 8-aligned buffers (operations-design.md "On-disk
//! struct discipline" rules 7–8).

use bytemuck::Pod;

use crate::{block_device::BlockDevice, error::StorageError};

/// Borrow the `T` at the start of `bytes`, which must be aligned for `T`.
pub fn view<T: Pod>(bytes: &[u8]) -> Result<&T, StorageError> {
    let need = size_of::<T>();
    let head = bytes.get(..need).ok_or(StorageError::BufferTooSmall {
        need,
        have: bytes.len(),
    })?;
    bytemuck::try_from_bytes(head).map_err(|_| StorageError::UnalignedBuffer {
        align: align_of::<T>(),
    })
}

/// Borrow the `count` consecutive `T`s at the start of `bytes`, which must be aligned for `T`.
pub fn view_slice<T: Pod>(bytes: &[u8], count: usize) -> Result<&[T], StorageError> {
    let need = count * size_of::<T>();
    let head = bytes.get(..need).ok_or(StorageError::BufferTooSmall {
        need,
        have: bytes.len(),
    })?;
    bytemuck::try_cast_slice(head).map_err(|_| StorageError::UnalignedBuffer {
        align: align_of::<T>(),
    })
}

/// Read `length` bytes (a multiple of 8) at `offset` into an 8-aligned buffer.
pub fn read_aligned<D: BlockDevice + ?Sized>(
    device: &D,
    offset: u64,
    length: usize,
) -> Result<Vec<u64>, StorageError> {
    debug_assert!(length.is_multiple_of(8), "aligned reads are whole words");
    let mut buffer = vec![0u64; length.div_ceil(8)];
    device.read_at(offset, bytemuck::cast_slice_mut(&mut buffer))?;
    Ok(buffer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn view_borrows_aligned_and_refuses_misaligned_or_short() {
        let words = [0x0102_0304_0506_0708u64, 9];
        let bytes: &[u8] = bytemuck::cast_slice(&words);
        assert_eq!(*view::<u64>(bytes).unwrap(), 0x0102_0304_0506_0708);
        assert_eq!(view_slice::<u64>(bytes, 2).unwrap(), &words);
        assert!(matches!(view::<u64>(&bytes[1..]), Err(StorageError::UnalignedBuffer { align: 8 })));
        assert!(matches!(view::<u64>(&bytes[..4]), Err(StorageError::BufferTooSmall { need: 8, have: 4 })));
    }
}
