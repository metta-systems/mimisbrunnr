//! One tree's node kept across commits (BTREE-DESIGN§1.3): the keys changed
//! since its last flush and the journal pin over them. A flush appends their
//! current values as one run.

use std::collections::BTreeSet;

use mimisbrunnr_storage::{
    BlockDevice, JournalPin, LoadedNode, StorageError,
    region::{Region, RegionKey, RegionParams, RunEntry},
};

/// A tree kept as one region, its node long-lived.
pub(crate) struct LiveTree<K> {
    /// `None` until the region is first read or written.
    node: Option<LoadedNode<K>>,
    dirty: BTreeSet<K>,
    pin: JournalPin,
}

impl<K> Default for LiveTree<K> {
    fn default() -> Self {
        Self { node: None, dirty: BTreeSet::new(), pin: JournalPin::default() }
    }
}

/// A clone has no node: its first flush writes the whole region.
impl<K: Clone> Clone for LiveTree<K> {
    fn clone(&self) -> Self {
        Self { node: None, dirty: self.dirty.clone(), pin: self.pin }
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
    /// The tree over the region at `offset`, read at mount.
    pub(crate) fn opened(region: Region) -> Self {
        Self { node: Some(LoadedNode::over(region)), ..Self::default() }
    }

    /// `key` changed in memory.
    pub(crate) fn touch(&mut self, key: K) {
        self.dirty.insert(key);
    }

    /// The changes since the last flush are journaled at or before `lsn`.
    pub(crate) fn note(&mut self, lsn: u64) {
        if !self.dirty.is_empty() {
            self.pin.record(lsn);
        }
    }

    /// The keys changed since the last flush.
    pub(crate) fn dirty(&self) -> &BTreeSet<K> {
        &self.dirty
    }

    /// The pin over the changes not yet flushed.
    pub(crate) fn pin(&self) -> &JournalPin {
        &self.pin
    }

    /// The node's region, once read or written.
    pub(crate) fn region(&self) -> Option<&Region> {
        self.node.as_ref().map(LoadedNode::region)
    }

    /// Append each changed key's value, `current(key)` (`None` a whiteout), as
    /// one run in the region at `offset`. A tree not yet read or written, or a
    /// run that does not fit, writes `all()` as the region's only run
    /// instead. Returns the entries written.
    pub(crate) fn flush<D: BlockDevice, E: From<StorageError>>(
        &mut self,
        device: &D,
        offset: u64,
        params: RegionParams,
        current: impl Fn(&K) -> Result<Option<Vec<u8>>, E>,
        all: impl FnOnce() -> Result<Vec<(K, Vec<u8>)>, E>,
    ) -> Result<usize, E> {
        if let Some(node) = &mut self.node
            && node.region().offset() == offset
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
                // TODO(ENGINE2): compact into a fresh region instead.
                Err(StorageError::RegionFull { .. }) => {}
                Err(error) => return Err(error.into()),
            }
        }
        let entries = all()?;
        let run: Vec<(K, RunEntry<'_>)> = entries.iter().map(|(key, value)| (key.clone(), RunEntry::Value(value))).collect();
        let mut region = Region::create_in_place(device, offset, params, &[])?;
        region.append_entries(device, 0, &run)?;
        self.node = Some(LoadedNode::over(region));
        self.clean();
        Ok(run.len())
    }

    fn clean(&mut self) {
        self.dirty.clear();
        self.pin = JournalPin::default();
    }
}
