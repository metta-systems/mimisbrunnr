//! `mimisbrunnr-meta` — object metadata: the object table and the backpointer table.
//!
//! Implements:
//!
//! - METADATA-DESIGN§1, §1.4 — `ObjectTable`: one COW radix tree of records per origin node,
//!   rooted in the `ObjectRoots` tree.
//! - METADATA-DESIGN§1.1, §1.2 — `ObjectRecord` (128 B) with its `ContentKind` and
//!   locators (`ExtentLocator`, `ChunksLocator`, `RemoteLocator`, inline content),
//!   `ReplicaRef`.
//! - METADATA-DESIGN§2.2 — `BackpointerKey` (location and owner), `BackpointerValue`,
//!   `OwnerKind` (with pinned discriminants), and the `BackpointerTable` persisted
//!   through the packed-key codec, with `owners_of` / `range_in_bucket` /
//!   `range_on_disk` scans.
//!
//! Not yet implemented:
//!
//! - WAL integration: `BackpointerInsert/Remove` (ENGINE5), `ReconcileMove` projection
//!   (RECONCILE2).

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
    object_table::ObjectTable,
    radix::{LEAF_RECORDS, MAX_LEVELS, RadixNodeHeader, inner_slots},
    record::{
        ChunksLocator, ContentKind, ExtentLocator, LOCATOR_SIZE, OBJECT_RECORD_SIZE, ObjectRecord,
        RECORD_FLAG_HASH_TWEAK, RECORD_VERSION, RemoteLocator, ReplicaRef,
    },
};
