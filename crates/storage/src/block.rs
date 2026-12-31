//! The block size and the tree kinds (FORMAT-DESIGN§1.2–1.3).

use crate::error::StorageError;

/// Logical block size — 4 KiB.
///
/// FORMAT-DESIGN§1.2.
pub const BLOCK_SIZE: usize = 4096;

/// `log2(BLOCK_SIZE)`.
pub const BLOCK_SIZE_LOG2: u8 = 12;

/// The tree a region belongs to, carried in its preamble's `kind`.
/// **Discriminants 0–26 are pinned by FORMAT-DESIGN§1.3.**
#[repr(u16)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BtreeKind {
    // Object metadata
    ObjectRoots = 0,
    ObjectTable = 1,
    ObjectHistory = 2,
    ContentMap = 3,
    // Term index
    Forward = 4,
    ForwardOverflow = 5,
    TermDictionary = 6,
    TermTable = 7,
    Postings = 8,
    Sequences = 9,
    // Deduplication
    ChunkIndex = 10,
    // Physical space
    Backpointer = 11,
    BucketAlloc = 12,
    FreespaceLru = 13,
    // Ontology and snapshots
    Ontology = 14,
    Snapshots = 15,
    // Subscriptions
    Subscriptions = 16,
    SubscriptionMembers = 17,
    SubscriptionEvents = 18,
    // Pool and cluster
    PoolState = 19,
    DiskDescriptors = 20,
    PlacementRules = 21,
    ClusterPeers = 22,
    Transfers = 23,
    // Reconcile
    ReconcileWork = 24,
    ReconcilePending = 25,
    ReconcileScan = 26,
}

impl BtreeKind {
    /// Decode a raw u16 into a `BtreeKind`.
    pub fn from_u16(value: u16) -> Result<Self, StorageError> {
        Ok(match value {
            0 => Self::ObjectRoots,
            1 => Self::ObjectTable,
            2 => Self::ObjectHistory,
            3 => Self::ContentMap,
            4 => Self::Forward,
            5 => Self::ForwardOverflow,
            6 => Self::TermDictionary,
            7 => Self::TermTable,
            8 => Self::Postings,
            9 => Self::Sequences,
            10 => Self::ChunkIndex,
            11 => Self::Backpointer,
            12 => Self::BucketAlloc,
            13 => Self::FreespaceLru,
            14 => Self::Ontology,
            15 => Self::Snapshots,
            16 => Self::Subscriptions,
            17 => Self::SubscriptionMembers,
            18 => Self::SubscriptionEvents,
            19 => Self::PoolState,
            20 => Self::DiskDescriptors,
            21 => Self::PlacementRules,
            22 => Self::ClusterPeers,
            23 => Self::Transfers,
            24 => Self::ReconcileWork,
            25 => Self::ReconcilePending,
            26 => Self::ReconcileScan,
            other => return Err(StorageError::InvalidBtreeKind(other)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn btree_kind_round_trips() {
        for raw in 0u16..=26 {
            let k = BtreeKind::from_u16(raw).unwrap();
            assert_eq!(k as u16, raw);
        }
        assert!(BtreeKind::from_u16(27).is_err());
        assert!(BtreeKind::from_u16(0x8000).is_err());
    }

    #[test]
    fn btree_kind_spec_discriminants_pinned() {
        // FORMAT-DESIGN§1.3, contiguous and grouped by subsystem.
        assert_eq!(BtreeKind::ObjectRoots as u16, 0);
        assert_eq!(BtreeKind::ContentMap as u16, 3);
        assert_eq!(BtreeKind::Forward as u16, 4);
        assert_eq!(BtreeKind::Postings as u16, 8);
        assert_eq!(BtreeKind::ChunkIndex as u16, 10);
        assert_eq!(BtreeKind::BucketAlloc as u16, 12);
        assert_eq!(BtreeKind::Ontology as u16, 14);
        assert_eq!(BtreeKind::PoolState as u16, 19);
        assert_eq!(BtreeKind::ClusterPeers as u16, 22);
        assert_eq!(BtreeKind::Transfers as u16, 23);
        assert_eq!(BtreeKind::ReconcileScan as u16, 26);
    }
}
