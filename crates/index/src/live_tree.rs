//! One tree's node kept across commits (BTREE-DESIGN§1.3): the keys changed
//! since its last flush and the journal pin over them. A flush appends their
//! current values as one run. Between flushes the tree's entries stay on the
//! device and are read through it (ENGINE-DESIGN§2.1); its owner holds only
//! what changed.

use std::{collections::BTreeSet, sync::Arc};

use mimisbrunnr_storage::{
    BlockDevice, JournalPin, LoadedNode, StorageError,
    region::{Placer, Region, RegionKey, RegionParams, RunEntry, Value},
};

use crate::error::IndexError;

/// A tree kept as one region, its node long-lived.
pub struct LiveTree<K> {
    /// `None` until the region is first read or written.
    node: Option<LoadedNode<K>>,
    dirty: BTreeSet<K>,
    pin: JournalPin,
    /// The device the region was read from or written to, read through for its entries.
    device: Option<Arc<dyn BlockDevice>>,
}

impl<K> Default for LiveTree<K> {
    fn default() -> Self {
        Self { node: None, dirty: BTreeSet::new(), pin: JournalPin::default(), device: None }
    }
}

/// A clone shares the device and reads the same region; its first flush writes the whole
/// region.
impl<K: RegionKey + Clone> Clone for LiveTree<K> {
    fn clone(&self) -> Self {
        let node = match (&self.node, &self.device) {
            (Some(node), Some(_)) => Some(LoadedNode::over(node.region().clone())),
            _ => None,
        };
        Self { node, dirty: self.dirty.clone(), pin: self.pin, device: self.device.clone() }
    }
}

/// Persistence state, not content: two trees always compare equal.
impl<K> PartialEq for LiveTree<K> {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl<K> Eq for LiveTree<K> {}

impl<K> std::fmt::Debug for LiveTree<K> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LiveTree")
            .field("open", &self.node.is_some())
            .field("dirty", &self.dirty.len())
            .field("pin", &self.pin)
            .finish()
    }
}

impl<K: RegionKey + Clone> LiveTree<K> {
    /// The tree over `region` on `device`, read at mount.
    pub fn opened(region: Region, device: Arc<dyn BlockDevice>) -> Self {
        Self { node: Some(LoadedNode::over(region)), device: Some(device), ..Self::default() }
    }

    /// `key` changed in memory.
    pub fn touch(&mut self, key: K) {
        self.dirty.insert(key);
    }

    /// The changes since the last flush are journaled at or before `lsn`.
    pub fn note(&mut self, lsn: u64) {
        if !self.dirty.is_empty() {
            self.pin.record(lsn);
        }
    }

    /// The keys changed since the last flush.
    pub fn dirty(&self) -> &BTreeSet<K> {
        &self.dirty
    }

    /// The pin over the changes not yet flushed.
    pub fn pin(&self) -> &JournalPin {
        &self.pin
    }

    /// The node's region, once read or written.
    pub fn region(&self) -> Option<&Region> {
        self.node.as_ref().map(LoadedNode::region)
    }

    /// Blocks the region holds so far: its header and every run appended.
    pub fn region_blocks(&self) -> u64 {
        self.region().map_or(0, |region| u64::from(region.next_block()))
    }

    /// The device the region is read through, once read or written.
    pub fn device(&self) -> Option<&Arc<dyn BlockDevice>> {
        self.device.as_ref()
    }

    /// The value the region holds for `key` as last flushed or read; the owner overlays
    /// what changed since. `None` before the tree is first written.
    pub fn read(&self, key: &K) -> Result<Option<Value>, IndexError> {
        match (&self.node, &self.device) {
            (Some(node), Some(device)) => Ok(node.region().lookup(device, key)?),
            _ => Ok(None),
        }
    }

    /// The region's live entries in `start..=end`, as last flushed or read.
    pub fn read_range(&self, start: &K, end: &K) -> Result<Vec<(K, Value)>, IndexError> {
        match (&self.node, &self.device) {
            (Some(node), Some(device)) => Ok(node.region().range(device, start, end)?),
            _ => Ok(Vec::new()),
        }
    }

    /// Every live entry of the region, as last flushed or read.
    pub fn read_all(&self) -> Result<Vec<(K, Value)>, IndexError> {
        match (&self.node, &self.device) {
            (Some(node), Some(device)) => Ok(node.region().entries(device)?),
            _ => Ok(Vec::new()),
        }
    }

    /// Append each changed key's value, `current(key)` (`None` a whiteout), as one run in the
    /// tree's region on `device`. A tree not yet written there, or a run that does not fit,
    /// moves: `all(tree)` (`tree` this tree as last flushed) is written, compacted, as the only
    /// run of a fresh region `place` allocates, with the next `node_seq` (BTREE-DESIGN§1.4).
    /// The owner reads the move from [`Self::region`]. Returns the entries written.
    pub fn flush<E: From<StorageError>>(
        &mut self,
        device: &Arc<dyn BlockDevice>,
        place: &mut Placer<'_>,
        mut params: RegionParams,
        current: impl Fn(&K) -> Result<Option<Vec<u8>>, E>,
        all: impl FnOnce(&Self) -> Result<Vec<(K, Vec<u8>)>, E>,
    ) -> Result<usize, E> {
        let same_device = self.device.as_ref().is_some_and(|held| Arc::ptr_eq(held, device));
        if let Some(node) = &mut self.node
            && same_device
        {
            let lsn = self.pin.lsn_max;
            for key in &self.dirty {
                match current(key)? {
                    Some(value) => node.insert(key.clone(), value, lsn),
                    None => node.remove(key.clone(), lsn),
                }
            }
            match node.flush(device) {
                Ok(written) => {
                    self.clean();
                    return Ok(written);
                }
                Err(StorageError::RegionFull { .. }) => {}
                Err(error) => return Err(error.into()),
            }
        }
        if self.node.is_none() && self.dirty.is_empty() {
            // Never written and nothing to write: the tree stays without a region.
            return Ok(0);
        }
        let entries = all(self)?;
        let run: Vec<(K, RunEntry<'_>)> = entries.iter().map(|(key, value)| (key.clone(), RunEntry::Value(value))).collect();
        params.node_seq = self.region().map_or(0, |region| region.header().node_seq + 1);
        let (offset, created_lsn) = place(&params)?;
        params.created_lsn = created_lsn;
        let mut region = Region::create(device, offset, params, &[])?;
        region.append_entries(device, 0, &run)?;
        self.node = Some(LoadedNode::over(region));
        self.device = Some(Arc::clone(device));
        self.clean();
        Ok(run.len())
    }

    fn clean(&mut self) {
        self.dirty.clear();
        self.pin = JournalPin::default();
    }
}
