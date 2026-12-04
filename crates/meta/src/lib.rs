//! `mimisbrunnr-meta` — object metadata wire structs and address helpers.
//!
//! Implements (*structs and helpers only*; live tree machinery is
//! a later phase):
//!
//! - METADATA-DESIGN§1.1, §1.2 — `ObjectRecord` (128 B) with its `ContentKind` and
//!   locators (`ExtentLocator`, `ChunksLocator`, `RemoteLocator`, inline content),
//!   `ReplicaRef`; radix-tree address translation. The COW radix tree itself is deferred.
//! - METADATA-DESIGN§2.2 — `BackpointerKey` (location and owner), `BackpointerValue`,
//!   `OwnerKind` (with pinned discriminants), and the `BackpointerTable` persisted
//!   through the packed-key codec, with `owners_of` / `range_in_bucket` /
//!   `range_on_disk` scans.
//!
//! Not yet implemented:
//!
//! - The live COW radix tree for the object table (METADATA-DESIGN§1):
//!   COW write path, journal-reclaim integration, leaf occupancy bitmap,
//!   merging of pending mutations past `last_persisted_lsn` — TODO(METADATA1).
//! - WAL integration: positional updates (METADATA1), `BackpointerInsert/Remove`
//!   (ENGINE5), `ReconcileMove` projection (RECONCILE2).

#![forbid(unsafe_code)]

mod backpointer;
mod error;
mod object_table;
mod radix;
mod record;
pub(crate) mod serde_pod_bytes;

pub use {
    backpointer::{
        BACKPOINTER_MAX_SECTORS, BACKPOINTER_TABLE_REGION_SIZE, BACKPOINTER_VALUE_SIZE,
        BackpointerKey, BackpointerTable, BackpointerValue, OwnerKind,
    },
    error::MetaError,
    object_table::{OBJECT_TABLE_REGION_SIZE, ObjectTable, ObjectTableKey},
    radix::{
        INNER_FANOUT, LEAF_RECORDS, MAX_LEVELS, RadixPath, oid_to_radix_path,
        oid_to_radix_path_with_leaf_fanout, radix_path_to_oid, radix_path_to_oid_with_leaf_fanout,
    },
    record::{
        ChunksLocator, ContentKind, ExtentLocator, LOCATOR_SIZE, OBJECT_RECORD_SIZE, ObjectRecord,
        RECORD_FLAG_HASH_TWEAK, RECORD_VERSION, RemoteLocator, ReplicaRef,
    },
};
