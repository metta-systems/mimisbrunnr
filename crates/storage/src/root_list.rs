//! The root list (ENGINE-DESIGN§1.2): a `RootListHead` and its `RootEntry`s, which a
//! `Checkpoint` journal entry carries to commit a root.

use {
    bytemuck::{Pod, Zeroable},
    static_assertions::const_assert_eq,
};

use crate::{
    block::BtreeKind,
    error::StorageError,
    node_ptr::{MAX_METADATA_REPLICAS, NODE_PTR_COPY_SIZE, NodePtr},
    root_pointer::BlockRef,
};

/// The head of a root list (ENGINE-DESIGN§1.2).
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Debug, Default, Eq, PartialEq)]
pub struct RootListHead {
    /// Journal LSN this root corresponds to; the newest checkpoint has the largest.
    pub lsn: u64, // [0..8]
    pub entry_count: u16, // [8..10]
    /// R: copies of every tree node; sizes each `RootEntry`.
    pub metadata_replicas: u8, // [10..11]
    pub _pad: [u8; 5], // [11..16]
    /// Next id of each [`IdKind`], indexed by it.
    pub id_counters: [u64; 8], // [16..80]
}

const_assert_eq!(core::mem::size_of::<RootListHead>(), 80);
const_assert_eq!(core::mem::offset_of!(RootListHead, entry_count), 8);
const_assert_eq!(core::mem::offset_of!(RootListHead, metadata_replicas), 10);
const_assert_eq!(core::mem::offset_of!(RootListHead, id_counters), 16);

/// Index into `RootListHead.id_counters` (ENGINE-DESIGN§1.2).
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IdKind {
    Term = 0,
    Tag = 1,
    Rule = 2,
    Subscription = 3,
    Snapshot = 4,
    PlacementRule = 5,
    Disk = 6,
    Scan = 7,
}

/// Bytes of a `RootEntry` before its `NodePtr`: `tree: u16`, `_pad: u16`, `scope: u32`.
const ROOT_ENTRY_HEAD: usize = 8;

/// One tree's root (ENGINE-DESIGN§1.2): its kind, scope (0) and root node.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RootEntry {
    pub tree: BtreeKind,
    pub scope: u32,
    pub root: NodePtr,
}

/// A root list: the head's fields and the entries, ascending by `(tree, scope)`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RootList {
    pub lsn: u64,
    metadata_replicas: u8,
    pub id_counters: [u64; 8],
    entries: Vec<RootEntry>,
}

impl RootList {
    /// An empty list whose nodes have `metadata_replicas` copies.
    pub fn new(metadata_replicas: u8) -> Result<Self, StorageError> {
        if !(1..=MAX_METADATA_REPLICAS).contains(&usize::from(metadata_replicas)) {
            return Err(StorageError::InvalidReplicaCount { replicas: usize::from(metadata_replicas) });
        }
        Ok(Self { lsn: 0, metadata_replicas, id_counters: [0; 8], entries: Vec::new() })
    }

    /// R, the copies of every tree node.
    pub fn metadata_replicas(&self) -> u8 {
        self.metadata_replicas
    }

    /// The entries, ascending by `(tree, scope)`.
    pub fn entries(&self) -> &[RootEntry] {
        &self.entries
    }

    /// The root of `tree` (scope 0), if the list names one.
    pub fn get(&self, tree: BtreeKind) -> Option<&NodePtr> {
        self.position(tree).ok().map(|index| &self.entries[index].root)
    }

    /// Name `root` as the root of `tree` (scope 0). Its copy count must be R.
    pub fn set(&mut self, tree: BtreeKind, root: NodePtr) -> Result<(), StorageError> {
        if root.replicas() != usize::from(self.metadata_replicas) {
            return Err(StorageError::InvalidReplicaCount { replicas: root.replicas() });
        }
        match self.position(tree) {
            Ok(index) => self.entries[index].root = root,
            Err(index) => self.entries.insert(index, RootEntry { tree, scope: 0, root }),
        }
        Ok(())
    }

    /// The next id of `kind`.
    pub fn id_counter(&self, kind: IdKind) -> u64 {
        self.id_counters[kind as usize]
    }

    /// Set the next id of `kind`.
    pub fn set_id_counter(&mut self, kind: IdKind, next: u64) {
        self.id_counters[kind as usize] = next;
    }

    fn position(&self, tree: BtreeKind) -> Result<usize, usize> {
        self.entries.binary_search_by_key(&(tree as u16, 0), |entry| (entry.tree as u16, entry.scope))
    }

    /// Bytes of one entry: `8 + 16 × R`.
    fn entry_len(&self) -> usize {
        ROOT_ENTRY_HEAD + NODE_PTR_COPY_SIZE * usize::from(self.metadata_replicas)
    }

    /// The encoded head and entries.
    pub fn encode(&self) -> Vec<u8> {
        let head = RootListHead {
            lsn: self.lsn,
            entry_count: self.entries.len() as u16,
            metadata_replicas: self.metadata_replicas,
            _pad: [0; 5],
            id_counters: self.id_counters,
        };
        let mut bytes = Vec::with_capacity(size_of::<RootListHead>() + self.entries.len() * self.entry_len());
        bytes.extend_from_slice(bytemuck::bytes_of(&head));
        for entry in &self.entries {
            bytes.extend_from_slice(&(entry.tree as u16).to_le_bytes());
            bytes.extend_from_slice(&0u16.to_le_bytes());
            bytes.extend_from_slice(&entry.scope.to_le_bytes());
            bytes.extend_from_slice(&entry.root.to_bytes());
        }
        bytes
    }

    /// Decode a list from the front of `bytes`; returns it and the bytes it took. A malformed
    /// list — padding set, R out of range, entries out of order, an unknown tree kind — is a
    /// defined error.
    pub fn decode(bytes: &[u8]) -> Result<(Self, usize), StorageError> {
        let head_len = size_of::<RootListHead>();
        let truncated = |needed| StorageError::RootListInvalid { reason: "truncated", at: needed };
        let head: RootListHead = bytemuck::pod_read_unaligned(bytes.get(..head_len).ok_or(truncated(head_len))?);
        if head._pad != [0; 5] {
            return Err(StorageError::RootListInvalid { reason: "head padding not zero", at: 11 });
        }
        let mut list = Self::new(head.metadata_replicas)?;
        list.lsn = head.lsn;
        list.id_counters = head.id_counters;
        let entry_len = list.entry_len();
        let end = head_len + usize::from(head.entry_count) * entry_len;
        let body = bytes.get(head_len..end).ok_or(truncated(end))?;
        for (index, entry) in body.chunks_exact(entry_len).enumerate() {
            let at = head_len + index * entry_len;
            let tree = BtreeKind::from_u16(u16::from_le_bytes([entry[0], entry[1]]))?;
            if entry[2..4] != [0, 0] {
                return Err(StorageError::RootListInvalid { reason: "entry padding not zero", at: at + 2 });
            }
            let scope = u32::from_le_bytes([entry[4], entry[5], entry[6], entry[7]]);
            let root = NodePtr::decode(&entry[ROOT_ENTRY_HEAD..], usize::from(head.metadata_replicas))?;
            if list.entries.last().is_some_and(|last| (last.tree as u16, last.scope) >= (tree as u16, scope)) {
                return Err(StorageError::RootListInvalid { reason: "entries out of order", at });
            }
            list.entries.push(RootEntry { tree, scope, root });
        }
        Ok((list, end))
    }

    /// The first copy of `tree`'s root, or [`BlockRef`]'s zero when the list names none.
    pub fn first_copy(&self, tree: BtreeKind) -> BlockRef {
        self.get(tree).map_or_else(BlockRef::default, |root| root.copies()[0])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(bucket_no: u32) -> NodePtr {
        NodePtr::new(&[BlockRef::new(0, bucket_no, 0, 1)]).unwrap()
    }

    #[test]
    fn a_list_round_trips_its_head_entries_and_counters() {
        let mut list = RootList::new(1).unwrap();
        list.lsn = 9 << 16;
        list.set_id_counter(IdKind::Term, 1 << 32);
        list.set(BtreeKind::Sequences, block(30)).unwrap();
        list.set(BtreeKind::ObjectTable, block(10)).unwrap();
        list.set(BtreeKind::Ontology, block(20)).unwrap();
        list.set(BtreeKind::ObjectTable, block(11)).unwrap();
        let mut bytes = list.encode();
        assert_eq!(bytes.len(), 80 + 3 * 24);
        bytes.extend_from_slice(&[0xEE; 8]);
        let (back, taken) = RootList::decode(&bytes).unwrap();
        assert_eq!(taken, 80 + 3 * 24);
        assert_eq!(back, list);
        assert_eq!(back.first_copy(BtreeKind::ObjectTable).bucket_no, 11);
        assert!(back.first_copy(BtreeKind::Subscriptions).is_null());
        let kinds: Vec<u16> = back.entries().iter().map(|entry| entry.tree as u16).collect();
        assert!(kinds.is_sorted());
    }

    #[test]
    fn a_malformed_list_is_a_defined_error() {
        let mut list = RootList::new(1).unwrap();
        list.set(BtreeKind::ObjectTable, block(10)).unwrap();
        list.set(BtreeKind::Ontology, block(20)).unwrap();
        let bytes = list.encode();
        assert!(RootList::decode(&bytes[..100]).is_err(), "truncated");
        let mut swapped = bytes.clone();
        let (first, second) = swapped[80..].split_at_mut(24);
        first.swap_with_slice(second);
        assert!(matches!(RootList::decode(&swapped), Err(StorageError::RootListInvalid { .. })), "out of order");
        let mut bad_replicas = bytes.clone();
        bad_replicas[10] = 5;
        assert!(RootList::decode(&bad_replicas).is_err(), "R out of range");
        assert!(RootList::new(1).unwrap().set(BtreeKind::Ontology, NodePtr::new(&[
            BlockRef::new(0, 1, 0, 1),
            BlockRef::new(1, 1, 0, 1),
        ]).unwrap()).is_err(), "copies differ from R");
    }
}
