//! The engine-level [`OpKind`] enum (SPECIFICATION-DESIGN§15).
//!
//! `OpKind` is the **engine-level** mutation set. It is distinct from
//! [`mimisbrunnr_journal::WalOpKind`] (JOURNAL-DESIGN§1.3), which has the full universe of
//! 32 byte-pinned WAL discriminants (object lifecycle, chunked-flow, bucket
//! lifecycle, backpointers, snapshots, reconcile, …). Each engine op projects
//! to one or more WAL ops; the mapping lives in
//! [`crate::wal_proj::project_op`].

use mimisbrunnr_journal::ReplicaSet;
use mimisbrunnr_types::{ObjectId, TagId, Value};

/// One engine-level mutation. Order matches SPECIFICATION-DESIGN§15 table.
#[derive(Debug, Clone, PartialEq)]
pub enum OpKind {
    /// Allocate a fresh `ObjectId`.
    CreateObject { oid: ObjectId },
    /// Mark an object tombstoned (SPECIFICATION-DESIGN§7).
    DeleteObject { oid: ObjectId },
    /// Add a tag with `Direct` origin; engine fans out implications as
    /// additional `Materialized` insertions (which are *not* logged again —
    /// they're recoverable from the original direct edge plus the ontology).
    AddTag { oid: ObjectId, tag: TagId },
    /// Remove a `Direct` tag and its derived materialised tags.
    RemoveTag { oid: ObjectId, tag: TagId },
    /// Set / overwrite a `(key, value)` attribute.
    SetAttr {
        oid: ObjectId,
        key: TagId,
        value: Value,
    },
    /// Remove an attribute by its term (INDEX-DESIGN§1.2).
    RemoveAttr { oid: ObjectId, term_id: u64 },
    /// Add a `(predicate, target)` relation.
    AddRelation {
        oid: ObjectId,
        predicate: TagId,
        target: ObjectId,
    },
    /// Remove a `(predicate, target)` relation.
    RemoveRelation {
        oid: ObjectId,
        predicate: TagId,
        target: ObjectId,
    },
    /// Place an object in a collection term it carries (INDEX-DESIGN§3.3).
    SetOrder { oid: ObjectId, term_id: u64, order: u64 },
    /// Respace a collection's positions.
    RenumberSequence { term_id: u64 },
    /// Non-chunked blob write — content metadata only; the blob bytes go to
    /// data buckets, at `replicas`.
    WriteBlob {
        oid: ObjectId,
        content_hash: [u8; 32],
        size: u64,
        /// The block checksum of the sectors written (JOURNAL-DESIGN§1.3).
        extent_sum: u64,
        replicas: ReplicaSet,
    },
    /// Content of at most 40 bytes, held in the object's record.
    WriteInline {
        oid: ObjectId,
        content_hash: [u8; 32],
        data: Vec<u8>,
    },
}
