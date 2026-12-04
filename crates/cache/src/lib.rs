//! `mimisbrunnr-cache` — a bounded cache of 4 KiB device blocks (ENGINE-DESIGN§2.1).
//!
//! [`BlockCache`] wraps a [`BlockDevice`] and is one itself: reads are served block by
//! block from the cache, a missed block is read from the device and inserted, writes go to
//! the device first and then update the cached blocks they overlap. Replacement is LRU
//! under a block budget. The cache knows nothing of trees; any client of a `BlockDevice`
//! can use it.

#![forbid(unsafe_code)]

use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

pub use mimisbrunnr_storage::BLOCK_SIZE;
use mimisbrunnr_storage::{BlockDevice, StorageError};

/// What the cache did so far, and what it holds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CacheStats {
    /// Block reads served from the cache.
    pub hits: u64,
    /// Block reads that went to the device.
    pub misses: u64,
    /// Blocks evicted to stay within the budget.
    pub evictions: u64,
    /// Blocks held now.
    pub resident_blocks: usize,
}

struct CachedBlock {
    bytes: Box<[u8]>,
    /// Position in the recency order: larger is more recent.
    stamp: u64,
}

#[derive(Default)]
struct State {
    blocks: HashMap<u64, CachedBlock>,
    /// `stamp → block number`, oldest first.
    recency: BTreeMap<u64, u64>,
    next_stamp: u64,
    stats: CacheStats,
}

impl State {
    fn touch(&mut self, block_no: u64) {
        let stamp = self.next_stamp;
        self.next_stamp += 1;
        if let Some(block) = self.blocks.get_mut(&block_no) {
            self.recency.remove(&block.stamp);
            block.stamp = stamp;
            self.recency.insert(stamp, block_no);
        }
    }

    fn insert(&mut self, block_no: u64, bytes: Box<[u8]>, budget: usize) {
        while self.blocks.len() >= budget {
            let Some((_, oldest)) = self.recency.pop_first() else { break };
            self.blocks.remove(&oldest);
            self.stats.evictions += 1;
        }
        let stamp = self.next_stamp;
        self.next_stamp += 1;
        self.recency.insert(stamp, block_no);
        self.blocks.insert(block_no, CachedBlock { bytes, stamp });
    }
}

/// A device seen through a bounded LRU cache of its 4 KiB blocks.
pub struct BlockCache<D> {
    device: D,
    budget_blocks: AtomicUsize,
    state: Mutex<State>,
}

impl<D: BlockDevice> BlockCache<D> {
    /// `device` cached in at most `budget_blocks` blocks (at least one).
    pub fn new(device: D, budget_blocks: usize) -> Self {
        Self { device, budget_blocks: AtomicUsize::new(budget_blocks.max(1)), state: Mutex::new(State::default()) }
    }

    /// The device underneath.
    pub fn device(&self) -> &D {
        &self.device
    }

    /// The block budget.
    pub fn budget_blocks(&self) -> usize {
        self.budget_blocks.load(Ordering::Relaxed)
    }

    /// Set the block budget (at least one), evicting the least recent blocks above it.
    pub fn set_budget_blocks(&self, budget_blocks: usize) {
        let budget_blocks = budget_blocks.max(1);
        self.budget_blocks.store(budget_blocks, Ordering::Relaxed);
        let mut state = self.lock();
        while state.blocks.len() > budget_blocks {
            let Some((_, oldest)) = state.recency.pop_first() else { break };
            state.blocks.remove(&oldest);
            state.stats.evictions += 1;
        }
    }

    /// What the cache did so far, and what it holds.
    pub fn stats(&self) -> CacheStats {
        let state = self.lock();
        CacheStats { resident_blocks: state.blocks.len(), ..state.stats }
    }

    /// Drop every cached block, keeping the statistics.
    pub fn clear(&self) {
        let mut state = self.lock();
        state.blocks.clear();
        state.recency.clear();
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        // A panic while holding the lock leaves only cached copies of device blocks behind.
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The bytes of block `block_no` that exist on the device: a full block, or the
    /// device's tail.
    fn block_length(&self, block_no: u64) -> usize {
        let start = block_no * BLOCK_SIZE as u64;
        self.device.capacity().saturating_sub(start).min(BLOCK_SIZE as u64) as usize
    }

    /// Copy the cached blocks `buf` at `offset` overlaps from `buf`.
    fn update_cached(&self, offset: u64, buf: &[u8]) {
        let mut state = self.lock();
        for (block_no, block_offset, range) in blocks_of(offset, buf.len()) {
            if let Some(block) = state.blocks.get_mut(&block_no) {
                block.bytes[block_offset..block_offset + range.len()].copy_from_slice(&buf[range]);
            }
        }
    }
}

/// `(block number, offset in the block, range of the buffer)` of each block a buffer of
/// `length` bytes at `offset` overlaps.
fn blocks_of(offset: u64, length: usize) -> impl Iterator<Item = (u64, usize, std::ops::Range<usize>)> {
    let mut done = 0;
    std::iter::from_fn(move || {
        if done >= length {
            return None;
        }
        let position = offset + done as u64;
        let block_no = position / BLOCK_SIZE as u64;
        let block_offset = (position % BLOCK_SIZE as u64) as usize;
        let take = (BLOCK_SIZE - block_offset).min(length - done);
        let range = done..done + take;
        done += take;
        Some((block_no, block_offset, range))
    })
}

impl<D: BlockDevice> BlockDevice for BlockCache<D> {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), StorageError> {
        let end = offset.checked_add(buf.len() as u64);
        if end.is_none_or(|end| end > self.device.capacity()) {
            return Err(StorageError::OutOfBounds { offset, length: buf.len() as u64, capacity: self.device.capacity() });
        }
        for (block_no, block_offset, range) in blocks_of(offset, buf.len()) {
            let mut state = self.lock();
            if let Some(block) = state.blocks.get(&block_no) {
                buf[range.clone()].copy_from_slice(&block.bytes[block_offset..block_offset + range.len()]);
                state.stats.hits += 1;
                state.touch(block_no);
                continue;
            }
            state.stats.misses += 1;
            drop(state);
            let mut bytes = vec![0u8; self.block_length(block_no)].into_boxed_slice();
            self.device.read_at(block_no * BLOCK_SIZE as u64, &mut bytes)?;
            buf[range.clone()].copy_from_slice(&bytes[block_offset..block_offset + range.len()]);
            let mut state = self.lock();
            // Another reader may have inserted it meanwhile; its copy is as good.
            if !state.blocks.contains_key(&block_no) {
                state.insert(block_no, bytes, self.budget_blocks());
            }
        }
        Ok(())
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<(), StorageError> {
        self.device.write_at(offset, buf)?;
        self.update_cached(offset, buf);
        Ok(())
    }

    fn capacity(&self) -> u64 {
        self.device.capacity()
    }

    fn sync(&self) -> Result<(), StorageError> {
        self.device.sync()
    }

    fn write_through(&self, offset: u64, buf: &[u8]) -> Result<bool, StorageError> {
        let written = self.device.write_through(offset, buf)?;
        if written {
            self.update_cached(offset, buf);
        }
        Ok(written)
    }
}

#[cfg(test)]
mod tests {
    use mimisbrunnr_storage::MemoryDevice;

    use super::*;

    fn patterned(capacity: usize) -> MemoryDevice {
        let device = MemoryDevice::new(capacity as u64);
        let bytes: Vec<u8> = (0..capacity).map(|index| (index % 251) as u8).collect();
        device.write_at(0, &bytes).unwrap();
        device
    }

    #[test]
    fn reads_across_blocks_match_the_device_and_repeat_from_the_cache() {
        let cache = BlockCache::new(patterned(5 * BLOCK_SIZE + 100), 16);
        let mut direct = vec![0u8; 3 * BLOCK_SIZE + 7];
        cache.device().read_at(BLOCK_SIZE as u64 - 3, &mut direct).unwrap();
        for _ in 0..2 {
            let mut cached = vec![0u8; direct.len()];
            cache.read_at(BLOCK_SIZE as u64 - 3, &mut cached).unwrap();
            assert_eq!(cached, direct);
        }
        let stats = cache.stats();
        assert_eq!((stats.misses, stats.hits, stats.resident_blocks), (5, 5, 5));
        let mut tail = [0u8; 100];
        cache.read_at(5 * BLOCK_SIZE as u64, &mut tail).unwrap();
        assert_eq!(tail[99], ((5 * BLOCK_SIZE + 99) % 251) as u8, "the device's short last block");
        assert!(matches!(cache.read_at(5 * BLOCK_SIZE as u64 + 1, &mut tail), Err(StorageError::OutOfBounds { .. })));
    }

    #[test]
    fn writes_reach_the_device_and_update_cached_blocks_only() {
        let cache = BlockCache::new(patterned(4 * BLOCK_SIZE), 16);
        let mut block = vec![0u8; BLOCK_SIZE];
        cache.read_at(0, &mut block).unwrap();
        cache.write_at(BLOCK_SIZE as u64 - 2, &[0xAA; 4]).unwrap();
        cache.read_at(0, &mut block).unwrap();
        assert_eq!(&block[BLOCK_SIZE - 2..], &[0xAA, 0xAA]);
        let mut on_device = [0u8; 4];
        cache.device().read_at(BLOCK_SIZE as u64 - 2, &mut on_device).unwrap();
        assert_eq!(on_device, [0xAA; 4]);
        assert_eq!(cache.stats().resident_blocks, 1, "a write inserts no block");
        let mut second = [0u8; 2];
        cache.read_at(BLOCK_SIZE as u64, &mut second).unwrap();
        assert_eq!(second, [0xAA, 0xAA]);
    }

    #[test]
    fn the_budget_bounds_resident_blocks_and_evicts_the_least_recent() {
        let cache = BlockCache::new(patterned(8 * BLOCK_SIZE), 3);
        let mut byte = [0u8; 1];
        for block_no in [0u64, 1, 2, 0, 3] {
            cache.read_at(block_no * BLOCK_SIZE as u64, &mut byte).unwrap();
        }
        let stats = cache.stats();
        assert_eq!((stats.resident_blocks, stats.evictions), (3, 1));
        let misses = stats.misses;
        cache.read_at(0, &mut byte).unwrap();
        assert_eq!(cache.stats().misses, misses, "block 0 was used recently and stayed");
        cache.read_at(BLOCK_SIZE as u64, &mut byte).unwrap();
        assert_eq!(cache.stats().misses, misses + 1, "block 1 was the least recent and went");
        for block_no in 0..8u64 {
            cache.read_at(block_no * BLOCK_SIZE as u64, &mut byte).unwrap();
            assert!(cache.stats().resident_blocks <= 3);
        }
    }
}
