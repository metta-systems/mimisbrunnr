//! Errors emitted by `mimisbrunnr-index`.

use mimisbrunnr_storage::StorageError;
use thiserror::Error;

/// Errors returned by the index crate.
#[derive(Debug, Error)]
pub enum IndexError {
    /// Buffer too small for the requested parse.
    #[error("buffer too small: need {need}, have {have}")]
    BufferTooSmall { need: usize, have: usize },

    /// Inline assertion count exceeds the 15-bit ceiling
    /// ([`crate::LEAF_ENTRY_TOTAL_MASK`]).
    #[error("assertion count {count} exceeds 15-bit ceiling (32K)")]
    AssertionCountOverflow { count: usize },

    /// Unknown `PackedAssertion::kind` discriminant.
    #[error("unknown packed-assertion kind: {0}")]
    InvalidAssertionKind(u8),

    /// Unknown `PackedAssertion::origin` discriminant.
    #[error("unknown packed-assertion origin: {0}")]
    InvalidAssertionOrigin(u8),

    /// Attempted operation on a tag that is not present in the index.
    #[error("tag not found")]
    TagNotFound,

    /// Attempted operation on an object that is not present in the index.
    #[error("object not found")]
    ObjectNotFound,

    /// CBOR encode failure.
    #[error("CBOR encode error: {0}")]
    CborEncode(String),

    /// CBOR decode failure.
    #[error("CBOR decode error: {0}")]
    CborDecode(String),

    /// Roaring bitmap (de)serialisation failure.
    #[error("roaring bitmap error: {0}")]
    Roaring(String),

    /// Underlying storage error (B+ tree region read/write).
    #[error("storage error: {0}")]
    Storage(#[from] StorageError),

    /// Flush attempted on a `TagStore` variant whose native on-disk shape
    /// (INDEX-DESIGN§3.3 OrderedStore / RankedStore root blocks) isn't implemented
    /// yet. Only Simple persists; INDEX2 / INDEX3 will lift this.
    #[error("tag store kind {0} is not yet supported by the native flush path")]
    UnsupportedStoreKind(u8),

    /// A tag's membership bitmap holds > 2³² entries and can't fit the
    /// 32-bit `cardinality` slot in `TagIndexLeafEntry` (INDEX-DESIGN§3.1).
    #[error("tag cardinality {0} exceeds u32::MAX")]
    CardinalityOverflow(u64),

    /// Tag-bitmap-page chain ran beyond the bitmap-area cap (smoke-test
    /// scale: 1 024 pages in the fixed tag bitmap area).
    #[error("tag bitmap area exhausted: needed page slot {needed}, cap {cap}")]
    BitmapAreaExhausted { needed: usize, cap: usize },

    /// A `ForwardOverflow` chain (INDEX-DESIGN§2.2) terminated unexpectedly — either
    /// `next_page` was zeroed mid-chain or a region's `payload_used`
    /// disagreed with the leaf entry's `total` slot.
    #[error("forward-overflow chain corrupt: {0}")]
    CorruptOverflowChain(&'static str),

    /// A `TermId` names no attribute term in the term table.
    #[error("unknown term {0:#x}")]
    UnknownTerm(u64),

    /// An attribute value of this key has no term in the term dictionary.
    #[error("attribute value of key {0:?} is not interned")]
    UninternedValue(mimisbrunnr_types::TagId),

    /// NaN is not an attribute value (INDEX-DESIGN§1.1).
    #[error("NaN is not an attribute value")]
    NanValue,

    /// A stored term's id is at or above the restored counter.
    #[error("term {term_id:#x} is at or above the term counter {next_term_id:#x}")]
    TermIdAboveCounter { term_id: u64, next_term_id: u64 },

    /// A term dictionary value is inconsistent.
    #[error("corrupt term dictionary entry: {0}")]
    CorruptDictEntry(&'static str),

    /// A term table record is not one this build reads.
    #[error("corrupt term record: {0}")]
    CorruptTermRecord(&'static str),

    /// A stored value failed to decode.
    #[error("value: {0}")]
    Value(#[from] mimisbrunnr_types::TypesError),

    /// Forward-overflow region area ran beyond its cap (fixed-offset area until ENGINE4).
    #[error("forward overflow area exhausted: needed region slot {needed}, cap {cap}")]
    OverflowAreaExhausted { needed: usize, cap: usize },
}
