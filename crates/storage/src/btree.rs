//! Tree nodes over regions: descent through inner nodes, which hold the
//! first key of each child, whole, with the child's `NodePtr` as value
//! (BTREE-DESIGN§1.2), and a loaded node's pending entries, flushed as one
//! appended run (BTREE-DESIGN§1.3).

use std::collections::BTreeMap;

use crate::{
    block::BtreeKind,
    block_device::BlockDevice,
    error::StorageError,
    journal_pin::JournalPin,
    node_ptr::NodePtr,
    region::{Region, RegionKey, RegionParams, RunEntry, Value},
    root_pointer::BlockRef,
};

/// A node in memory (BTREE-DESIGN§1.3): its region's header and run
/// indexes, the entries not yet written to it, and the journal pin over them.
pub struct LoadedNode<K> {
    region: Region,
    /// `None` is a delete, written as a whiteout.
    pending: BTreeMap<K, Option<Vec<u8>>>,
    pin: JournalPin,
}

impl<K: RegionKey + Clone> LoadedNode<K> {
    /// A node in a new, empty region at byte `offset`.
    pub fn create<D: BlockDevice>(device: &D, offset: u64, params: RegionParams) -> Result<Self, StorageError> {
        Ok(Self::over(Region::create(device, offset, params, &[])?))
    }

    /// The node in the region at byte `offset`, which must belong to `kind`.
    pub fn open<D: BlockDevice>(device: &D, offset: u64, kind: BtreeKind) -> Result<Self, StorageError> {
        Ok(Self::over(Region::open(device, offset, kind)?))
    }

    /// A node over a region already read or written.
    pub fn over(region: Region) -> Self {
        Self { region, pending: BTreeMap::new(), pin: JournalPin::default() }
    }

    /// Set `key` to `value`, journaled at `lsn`.
    pub fn insert(&mut self, key: K, value: Vec<u8>, lsn: u64) {
        self.pending.insert(key, Some(value));
        self.pin.record(lsn);
    }

    /// Delete `key`, journaled at `lsn`.
    pub fn remove(&mut self, key: K, lsn: u64) {
        self.pending.insert(key, None);
        self.pin.record(lsn);
    }

    /// The value of `key`: the pending entries first, then the runs.
    pub fn lookup<D: BlockDevice>(&self, device: &D, key: &K) -> Result<Option<Vec<u8>>, StorageError> {
        match self.pending.get(key) {
            Some(pending) => Ok(pending.clone()),
            None => Ok(self.region.lookup(device, key)?.map(|value| value.to_vec())),
        }
    }

    /// The pin over the pending entries; inactive when there are none.
    pub fn pin(&self) -> &JournalPin {
        &self.pin
    }

    /// The node's region.
    pub fn region(&self) -> &Region {
        &self.region
    }

    /// Append the pending entries, deletes as whiteouts, as one run at the
    /// region's next free block, with `journal_seq` the newest pending LSN,
    /// and clear the pin. Writes nothing when nothing is pending. Fails with
    /// [`StorageError::RegionFull`], keeping the entries pending, when the
    /// run does not fit: the node needs compaction (BTREE-DESIGN§1.4).
    pub fn flush<D: BlockDevice>(&mut self, device: &D) -> Result<usize, StorageError> {
        if self.pending.is_empty() {
            return Ok(0);
        }
        let entries: Vec<(K, RunEntry<'_>)> = self
            .pending
            .iter()
            .map(|(key, value)| (key.clone(), value.as_deref().map_or(RunEntry::Whiteout, RunEntry::Value)))
            .collect();
        self.region.append_entries(device, self.pin.lsn_max, &entries)?;
        let written = entries.len();
        drop(entries);
        self.pending.clear();
        self.pin = JournalPin::default();
        Ok(written)
    }
}

/// The value stored for `key` in the tree whose root node `root` names, or
/// `None` when absent. `resolve` maps each copy a pointer names to its disk's
/// device and `bucket_size_log2`, after the dereference check
/// (ALLOCATION-DESIGN§1.3); `replicas` is `R` of every `NodePtr` in the tree.
///
/// Fails with [`StorageError::RegionCorrupt`] when a child's first key is
/// below its separator or its level is not one below its parent's, and with
/// `resolve`'s [`StorageError::StaleBlockRef`] when no copy of a node passes it.
pub fn tree_lookup<'device, D: BlockDevice + 'device, K: RegionKey>(
    resolve: impl Fn(&BlockRef) -> Result<(&'device D, u8), StorageError>,
    root: &NodePtr,
    kind: BtreeKind,
    replicas: usize,
    key: &K,
) -> Result<Option<Value>, StorageError> {
    let (mut device, mut node) = open_node(&resolve, root, kind)?;
    loop {
        let level = node.header().level;
        if level == 0 {
            return node.lookup(device, key);
        }
        // Every key of a child is at least its separator, so a key below the
        // first separator is in no child.
        let Some((separator, pointer)) = node.floor(device, key)? else {
            return Ok(None);
        };
        let child_pointer = NodePtr::decode(&pointer, replicas)?;
        let (child_device, child) = open_node(&resolve, &child_pointer, kind)?;
        if child.header().level + 1 != level {
            return Err(StorageError::RegionCorrupt("child level is not one below its parent's"));
        }
        if child.first_key::<K>()?.is_some_and(|first| first < separator) {
            return Err(StorageError::RegionCorrupt("child's first key is below its separator"));
        }
        (device, node) = (child_device, child);
    }
}

/// Open the first copy of `pointer` that resolves and whose region loads; when none does and a
/// copy failed the dereference check, that is the error.
fn open_node<'device, D: BlockDevice + 'device>(
    resolve: &impl Fn(&BlockRef) -> Result<(&'device D, u8), StorageError>,
    pointer: &NodePtr,
    kind: BtreeKind,
) -> Result<(&'device D, Region), StorageError> {
    let mut stale = None;
    for copy in pointer.copies() {
        let (device, bucket_size_log2) = match resolve(copy) {
            Ok(resolved) => resolved,
            Err(error @ StorageError::StaleBlockRef { .. }) => {
                stale = Some(error);
                continue;
            }
            Err(_) => continue,
        };
        if let Ok(region) = Region::open(device, copy.byte_offset(bucket_size_log2), kind) {
            return Ok((device, region));
        }
    }
    Err(stale.unwrap_or(StorageError::NoReplicaVerified { replicas: pointer.replicas() }))
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;
    use crate::{
        FileBlockDevice,
        region::{FieldKind, RegionParams, RunEntry},
        root_pointer::BlockRef,
    };

    const BUCKET_SIZE_LOG2: u8 = 20;
    const REGION_SIZE: u64 = 256 * 1024;

    /// A key shaped like the term dictionary's: seven fields, 49 bytes unpacked.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
    struct DictionaryShapedKey {
        kind: u8,
        key: u32,
        parent: u64,
        value: [u64; 2],
        term_id: u64,
        snapshot: u32,
    }

    impl RegionKey for DictionaryShapedKey {
        const FIELDS: &'static [FieldKind] = &[
            FieldKind::Unsigned,
            FieldKind::Unsigned,
            FieldKind::Unsigned,
            FieldKind::BigEndianBytes,
            FieldKind::BigEndianBytes,
            FieldKind::Unsigned,
            FieldKind::Unsigned,
        ];
        fn field_values(&self, out: &mut [u64]) {
            out.copy_from_slice(&[
                u64::from(self.kind),
                u64::from(self.key),
                self.parent,
                self.value[0],
                self.value[1],
                self.term_id,
                u64::from(self.snapshot),
            ]);
        }
        fn from_field_values(fields: &[u64]) -> Result<Self, StorageError> {
            Ok(Self {
                kind: fields[0] as u8,
                key: fields[1] as u32,
                parent: fields[2],
                value: [fields[3], fields[4]],
                term_id: fields[5],
                snapshot: fields[6] as u32,
            })
        }
    }

    /// A 32-byte chunk hash as four big-endian fields.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
    struct ChunkHash([u64; 4]);

    impl RegionKey for ChunkHash {
        const FIELDS: &'static [FieldKind] = &[FieldKind::BigEndianBytes; 4];
        fn field_values(&self, out: &mut [u64]) {
            out.copy_from_slice(&self.0);
        }
        fn from_field_values(fields: &[u64]) -> Result<Self, StorageError> {
            Ok(Self([fields[0], fields[1], fields[2], fields[3]]))
        }
    }

    /// Lays regions out one after another on one device and builds a tree
    /// bottom-up: leaves of `per_leaf` keys, inner nodes of `fan_out` children.
    struct TreeBuilder {
        device: FileBlockDevice,
        next_offset: u64,
        kind: BtreeKind,
    }

    impl TreeBuilder {
        fn new(dir: &TempDir, kind: BtreeKind) -> Self {
            let device = FileBlockDevice::open(&dir.path().join("tree.img"), 64 << 20).unwrap();
            Self { device, next_offset: 1 << BUCKET_SIZE_LOG2, kind }
        }

        fn node<K: RegionKey + Copy>(&mut self, level: u8, entries: &[(K, Vec<u8>)]) -> NodePtr {
            let offset = self.next_offset;
            self.next_offset += REGION_SIZE;
            let params = RegionParams { kind: self.kind, level, region_size_log2: 18, node_seq: offset, created_lsn: 0 };
            let mut region = Region::create(&self.device, offset, params, &[]).unwrap();
            let run: Vec<(K, RunEntry<'_>)> = entries.iter().map(|(key, value)| (*key, RunEntry::Value(value))).collect();
            region.append_entries(&self.device, 0, &run).unwrap();
            NodePtr::new(&[BlockRef::from_byte_offset(0, offset, BUCKET_SIZE_LOG2, 1).unwrap()]).unwrap()
        }

        /// Three levels over `keys` (sorted): returns the root.
        fn three_levels<K: RegionKey + Copy + core::fmt::Debug>(
            &mut self,
            keys: &[K],
            per_leaf: usize,
            fan_out: usize,
        ) -> NodePtr {
            let mut children: Vec<(K, NodePtr)> = keys
                .chunks(per_leaf)
                .map(|chunk| {
                    let entries: Vec<(K, Vec<u8>)> =
                        chunk.iter().enumerate().map(|(index, key)| (*key, value_for(index, key))).collect();
                    (chunk[0], self.node(0, &entries))
                })
                .collect();
            for level in 1..=2 {
                children = children
                    .chunks(fan_out)
                    .map(|chunk| {
                        let entries: Vec<(K, Vec<u8>)> =
                            chunk.iter().map(|(separator, pointer)| (*separator, pointer.to_bytes())).collect();
                        (chunk[0].0, self.node(level, &entries))
                    })
                    .collect();
            }
            assert_eq!(children.len(), 1, "the top level is one root");
            children.pop().unwrap().1
        }

        fn lookup<K: RegionKey>(&self, root: &NodePtr, key: &K) -> Result<Option<Value>, StorageError> {
            tree_lookup(|_| Ok((&self.device, BUCKET_SIZE_LOG2)), root, self.kind, 1, key)
        }
    }

    fn value_for<K: core::fmt::Debug>(_index: usize, key: &K) -> Vec<u8> {
        format!("{key:?}").into_bytes()
    }

    fn dictionary_key(index: u64) -> DictionaryShapedKey {
        DictionaryShapedKey {
            kind: 1,
            key: 7 + (index / 500) as u32,
            parent: 0,
            value: [index.wrapping_mul(0x9E37_79B9_7F4A_7C15), !index],
            term_id: (1 << 32) + index,
            snapshot: 0,
        }
    }

    fn chunk_hash(index: u64) -> ChunkHash {
        ChunkHash(spread(index))
    }

    /// Spread-out 256-bit values (splitmix64) standing in for hashes.
    fn spread(index: u64) -> [u64; 4] {
        let mut state = index.wrapping_add(0x9E37_79B9_7F4A_7C15);
        core::array::from_fn(|_| {
            state ^= state >> 30;
            state = state.wrapping_mul(0xBF58_476D_1CE4_E5B9);
            state ^= state >> 27;
            state = state.wrapping_mul(0x94D0_49BB_1331_11EB);
            state ^ (state >> 31)
        })
    }

    fn check_descent<K: RegionKey + Copy + core::fmt::Debug>(kind: BtreeKind, mut keys: Vec<K>, absent: &[K]) {
        keys.sort();
        let dir = TempDir::new().unwrap();
        let mut builder = TreeBuilder::new(&dir, kind);
        // 1 000 keys: 20 leaves, 4 inner nodes, one root.
        let root = builder.three_levels(&keys, 50, 5);
        for key in &keys {
            let found = builder.lookup(&root, key).unwrap().expect("present key");
            assert_eq!(found.as_bytes(), value_for(0, key).as_slice(), "{key:?}");
        }
        for key in absent {
            assert!(builder.lookup(&root, key).unwrap().is_none(), "{key:?}");
        }
    }

    #[test]
    fn term_dictionary_keys_descend_correctly_across_three_levels() {
        let keys: Vec<DictionaryShapedKey> = (0..1_000).map(dictionary_key).collect();
        let below_all = DictionaryShapedKey { kind: 0, ..dictionary_key(0) };
        let between = DictionaryShapedKey { snapshot: 1, ..dictionary_key(10) };
        let above_all = DictionaryShapedKey { kind: 9, ..dictionary_key(0) };
        check_descent(BtreeKind::TermDictionary, keys, &[below_all, between, above_all]);
    }

    #[test]
    fn chunk_hashes_descend_correctly_across_three_levels() {
        let keys: Vec<ChunkHash> = (0..1_000).map(chunk_hash).collect();
        let absent: Vec<ChunkHash> = (1_000..1_050).map(chunk_hash).collect();
        check_descent(BtreeKind::ChunkIndex, keys, &absent);
    }

    #[test]
    fn a_child_whose_first_key_is_below_its_separator_is_corruption() {
        let dir = TempDir::new().unwrap();
        let mut builder = TreeBuilder::new(&dir, BtreeKind::ChunkIndex);
        let leaf = builder.node(0, &[(ChunkHash([1, 0, 0, 0]), vec![1]), (ChunkHash([5, 0, 0, 0]), vec![5])]);
        let root = builder.node(1, &[(ChunkHash([3, 0, 0, 0]), leaf.to_bytes())]);
        assert!(matches!(
            builder.lookup(&root, &ChunkHash([5, 0, 0, 0])),
            Err(StorageError::RegionCorrupt("child's first key is below its separator"))
        ));
    }

    #[test]
    fn a_child_pointer_with_a_tampered_generation_fails_the_read_with_stale_block_ref() {
        let dir = TempDir::new().unwrap();
        let mut builder = TreeBuilder::new(&dir, BtreeKind::ChunkIndex);
        let leaf = builder.node(0, &[(ChunkHash([1, 0, 0, 0]), vec![1])]);
        let mut tampered = leaf.copies()[0];
        tampered.generation = 2;
        let fresh_root = builder.node(1, &[(ChunkHash([1, 0, 0, 0]), leaf.to_bytes())]);
        let stale_root = builder.node(1, &[(ChunkHash([1, 0, 0, 0]), NodePtr::new(&[tampered]).unwrap().to_bytes())]);
        // Every bucket the builder wrote is at generation 1.
        let mut generations = crate::alloc::BucketAllocTable::new();
        for bucket_no in 0..64 {
            generations.insert(bucket_no, crate::alloc::BucketAllocEntry::new(1, crate::alloc::BucketKind::Node, 0, 0));
        }
        let checked = |copy: &BlockRef| generations.check(copy).map(|()| (&builder.device, BUCKET_SIZE_LOG2));
        let key = ChunkHash([1, 0, 0, 0]);
        assert_eq!(tree_lookup(checked, &fresh_root, builder.kind, 1, &key).unwrap().unwrap().as_bytes(), [1]);
        assert!(matches!(
            tree_lookup(checked, &stale_root, builder.kind, 1, &key),
            Err(StorageError::StaleBlockRef { expected: 2, actual: 1 })
        ));
    }

    #[test]
    fn a_child_at_the_wrong_level_is_corruption() {
        let dir = TempDir::new().unwrap();
        let mut builder = TreeBuilder::new(&dir, BtreeKind::ChunkIndex);
        let leaf = builder.node(0, &[(ChunkHash([1, 0, 0, 0]), vec![1])]);
        let root = builder.node(2, &[(ChunkHash([1, 0, 0, 0]), leaf.to_bytes())]);
        assert!(matches!(
            builder.lookup(&root, &ChunkHash([1, 0, 0, 0])),
            Err(StorageError::RegionCorrupt("child level is not one below its parent's"))
        ));
    }

    fn loaded_node(dir: &TempDir) -> (FileBlockDevice, LoadedNode<u64>) {
        let device = FileBlockDevice::open(&dir.path().join("node.img"), 1 << 20).unwrap();
        let params = RegionParams { kind: BtreeKind::Forward, level: 0, region_size_log2: 18, node_seq: 1, created_lsn: 0 };
        let node = LoadedNode::create(&device, 0, params).unwrap();
        (device, node)
    }

    #[test]
    fn modifying_one_entry_of_a_1000_entry_node_appends_one_index_and_one_data_block() {
        let dir = TempDir::new().unwrap();
        let (device, mut node) = loaded_node(&dir);
        for key in 0..1_000u64 {
            node.insert(key, key.to_le_bytes().to_vec(), key + 1);
        }
        assert_eq!(node.pin().count, 1_000);
        node.flush(&device).unwrap();
        assert!(!node.pin().is_active());
        let before = node.region().next_block();

        node.insert(500, b"changed".to_vec(), 2_000);
        assert_eq!(node.flush(&device).unwrap(), 1);
        assert_eq!(node.region().next_block(), before + 2, "one index block and one data block");
        assert_eq!(node.flush(&device).unwrap(), 0, "nothing pending writes nothing");
        assert_eq!(node.region().next_block(), before + 2);

        let reopened = LoadedNode::<u64>::open(&device, 0, BtreeKind::Forward).unwrap();
        assert_eq!(reopened.lookup(&device, &500).unwrap(), Some(b"changed".to_vec()));
        assert_eq!(reopened.lookup(&device, &499).unwrap(), Some(499u64.to_le_bytes().to_vec()));
    }

    #[test]
    fn a_delete_survives_flush_and_reopen() {
        let dir = TempDir::new().unwrap();
        let (device, mut node) = loaded_node(&dir);
        for key in 0..10u64 {
            node.insert(key, vec![key as u8], key + 1);
        }
        node.flush(&device).unwrap();
        node.remove(3, 20);
        assert_eq!(node.lookup(&device, &3).unwrap(), None, "pending delete hides the flushed entry");
        assert_eq!(node.pin().lsn_max, 20);
        node.flush(&device).unwrap();

        let reopened = LoadedNode::<u64>::open(&device, 0, BtreeKind::Forward).unwrap();
        assert_eq!(reopened.lookup(&device, &3).unwrap(), None);
        let keys: Vec<u64> = reopened.region().entries::<_, u64>(&device).unwrap().into_iter().map(|(key, _)| key).collect();
        assert_eq!(keys, [0, 1, 2, 4, 5, 6, 7, 8, 9]);
    }

    #[test]
    fn a_run_that_does_not_fit_stays_pending() {
        let dir = TempDir::new().unwrap();
        let device = FileBlockDevice::open(&dir.path().join("small.img"), 1 << 20).unwrap();
        let params = RegionParams { kind: BtreeKind::Forward, level: 0, region_size_log2: 13, node_seq: 1, created_lsn: 0 };
        let mut node = LoadedNode::<u64>::create(&device, 0, params).unwrap();
        for key in 0..2_000u64 {
            node.insert(key, vec![0; 64], 1);
        }
        assert!(matches!(node.flush(&device), Err(StorageError::RegionFull { .. })));
        assert!(node.pin().is_active());
        assert_eq!(node.lookup(&device, &1_999).unwrap(), Some(vec![0; 64]));
    }

    #[test]
    fn a_node_of_another_tree_is_not_read() {
        let dir = TempDir::new().unwrap();
        let mut builder = TreeBuilder::new(&dir, BtreeKind::ChunkIndex);
        let root = builder.node(0, &[(ChunkHash([1, 0, 0, 0]), vec![1])]);
        builder.kind = BtreeKind::TermDictionary;
        assert!(matches!(
            builder.lookup(&root, &ChunkHash([1, 0, 0, 0])),
            Err(StorageError::NoReplicaVerified { replicas: 1 })
        ));
    }
}
