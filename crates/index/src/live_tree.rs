//! One tree kept open across commits (BTREE-DESIGN§1.3): the keys changed
//! since its last flush and the journal pin over them. A flush records their
//! current values in the leaves they fall in. Between flushes the tree's
//! entries stay on the device and are read through it (ENGINE-DESIGN§2.1);
//! its owner holds only what changed.

use std::{collections::BTreeSet, sync::Arc};

use mimisbrunnr_storage::{
    BlockDevice, BtreeKind, JournalPin, NodePtr, SplitTree, StorageError,
    region::{Placer, RefCheck, RegionKey, RegionParams, RunEntry, Value},
};

/// A journaled tree, its nodes long-lived.
pub struct LiveTree<K> {
    /// `None` until the tree is first read or written.
    tree: Option<SplitTree<K>>,
    dirty: BTreeSet<K>,
    pin: JournalPin,
    /// The device the tree was read from or written to, read through for its entries.
    device: Option<Arc<dyn BlockDevice>>,
}

/// Where a tree lies: what its root slot names and every region its nodes take.
#[derive(Clone, Debug)]
pub struct TreeRegions {
    pub root: NodePtr,
    /// Each node's pointer and `region_size_log2`.
    pub nodes: Vec<(NodePtr, u8)>,
}

impl<K> Default for LiveTree<K> {
    fn default() -> Self {
        Self { tree: None, dirty: BTreeSet::new(), pin: JournalPin::default(), device: None }
    }
}

/// A clone shares the device and reads the same regions.
impl<K: RegionKey + Clone> Clone for LiveTree<K> {
    fn clone(&self) -> Self {
        Self { tree: self.tree.clone(), dirty: self.dirty.clone(), pin: self.pin, device: self.device.clone() }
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
            .field("open", &self.tree.is_some())
            .field("dirty", &self.dirty.len())
            .field("pin", &self.pin)
            .finish()
    }
}

impl<K: RegionKey + Clone> LiveTree<K> {
    /// Open the tree of `kind` whose root `root` names on `device`, every copy a pointer names
    /// passing `check` before it is read, as the root committed at `committed_lsn` left it
    /// ([`SplitTree::open`]).
    pub fn open(
        device: &Arc<dyn BlockDevice>,
        check: &RefCheck<'_>,
        root: &NodePtr,
        kind: BtreeKind,
        committed_lsn: u64,
    ) -> Result<Self, StorageError> {
        let tree = SplitTree::open(|copy| Ok((device, check(copy)?)), root, kind, committed_lsn)?;
        Ok(Self { tree: Some(tree), device: Some(Arc::clone(device)), ..Self::default() })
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

    /// Where the tree lies, once read or written.
    pub fn regions(&self) -> Option<TreeRegions> {
        self.tree.as_ref().map(|tree| TreeRegions {
            root: tree.root().clone(),
            nodes: tree.regions().map(|(pointer, region)| (pointer.clone(), region.header().region_size_log2)).collect(),
        })
    }

    /// Runs in the tree's leaves, once read or written.
    pub fn run_count(&self) -> Option<usize> {
        self.tree.as_ref().map(SplitTree::run_count)
    }

    /// Blocks the tree's regions hold so far: their headers and every run appended.
    pub fn region_blocks(&self) -> u64 {
        self.tree.iter().flat_map(SplitTree::regions).map(|(_, region)| u64::from(region.next_block())).sum()
    }

    /// The device the tree is read through, once read or written.
    pub fn device(&self) -> Option<&Arc<dyn BlockDevice>> {
        self.device.as_ref()
    }

    /// Whether the tree was read from or written to `device`, so a flush there records only
    /// what changed.
    pub fn is_on(&self, device: &Arc<dyn BlockDevice>) -> bool {
        self.tree.is_some() && self.device.as_ref().is_some_and(|held| Arc::ptr_eq(held, device))
    }

    /// The value the tree holds for `key` as last flushed or read; the owner overlays
    /// what changed since. `None` before the tree is first written.
    pub fn read(&self, key: &K) -> Result<Option<Value>, StorageError> {
        match (&self.tree, &self.device) {
            (Some(tree), Some(device)) => tree.lookup(device, key),
            _ => Ok(None),
        }
    }

    /// The tree's live entries in `start..=end`, as last flushed or read.
    pub fn read_range(&self, start: &K, end: &K) -> Result<Vec<(K, Value)>, StorageError> {
        match (&self.tree, &self.device) {
            (Some(tree), Some(device)) => tree.range(device, start, end),
            _ => Ok(Vec::new()),
        }
    }

    /// Every live entry of the tree, as last flushed or read.
    pub fn read_all(&self) -> Result<Vec<(K, Value)>, StorageError> {
        match (&self.tree, &self.device) {
            (Some(tree), Some(device)) => tree.entries(device),
            _ => Ok(Vec::new()),
        }
    }

    /// Record each changed key's value, `current(key)` (`None` a delete), in the tree on
    /// `device`: a run appended to each changed leaf, or the leaf compacted into regions
    /// `place` allocates (BTREE-DESIGN§1.4). A tree not yet written there is written whole
    /// from `all(tree)` (`tree` this tree as last flushed). The owner reads a move from
    /// [`Self::regions`]. On error nothing is forgotten, and a later flush records the same
    /// keys. Returns the entries written.
    pub fn flush<E: From<StorageError>>(
        &mut self,
        device: &Arc<dyn BlockDevice>,
        place: &mut Placer<'_>,
        params: RegionParams,
        current: impl Fn(&K) -> Result<Option<Vec<u8>>, E>,
        all: impl FnOnce(&Self) -> Result<Vec<(K, Vec<u8>)>, E>,
    ) -> Result<usize, E> {
        let written = if self.is_on(device)
            && let Some(tree) = &mut self.tree
        {
            let changes = self.dirty.iter().map(|key| Ok((key.clone(), current(key)?))).collect::<Result<Vec<_>, E>>()?;
            let written = changes.len();
            tree.apply(device, changes, self.pin.lsn_max, place)?;
            written
        } else {
            if self.tree.is_none() && self.dirty.is_empty() {
                // Never written and nothing to write: the tree stays without a region.
                return Ok(0);
            }
            let entries = all(self)?;
            let run: Vec<(K, RunEntry<'_>)> = entries.iter().map(|(key, value)| (key.clone(), RunEntry::Value(value))).collect();
            self.tree = Some(SplitTree::write(device, params, &run, place)?);
            self.device = Some(Arc::clone(device));
            run.len()
        };
        self.dirty.clear();
        self.pin = JournalPin::default();
        Ok(written)
    }
}
