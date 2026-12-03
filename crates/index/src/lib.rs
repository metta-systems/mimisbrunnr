//! `mimisbrunnr-index` — forward / tag / term / chunk indices.
//!
//! Implements the on-disk *struct shapes* and the in-memory mirror shapes
//! pinned by INDEX-DESIGN§2 (Forward Index), INDEX-DESIGN§3 (Tag Inverted Index), INDEX-DESIGN§4 (term
//! dictionary and table, chunk index) and ENGINE-DESIGN§2 (in-memory mirrors). The live
//! BTREE-DESIGN§1 B+ tree backing is **out of scope for this phase** — every persistent
//! structure here exposes serialise/deserialise helpers based on CBOR
//! (`ciborium`) so the engine can treat them as opaque blobs in the index
//! zone until BTREE-DESIGN§1 is wired up properly.
//!
//! Public surface:
//!
//! - On-disk wire structs (`PackedAssertion`, `LeafEntry`,
//!   `TagIndexLeafEntry`, `DictEntry`, `TermRecordHead`,
//!   `SequencePageHeader`, `RankedPageHeader`, `ChunkParamsRecord`,
//!   `ChunkListEntry`, `ChunkIndexLeafEntry`).
//! - `NormalisedValue` — order-preserving 16-byte encoding of `Value`.
//! - In-memory mirrors:
//!   - `TagStore` enum (Simple / Ordered / Ranked).
//!   - `TagIndex`, `TermIndex`, `ForwardIndex`, `ChunkIndex`.
//!   - `FacetedExplorer` helper (SPECIFICATION-DESIGN§5.6).
//!
//! Each mirror persists through its own BTREE-DESIGN§1 B+ tree region; the
//! per-mirror CBOR `serialise/deserialise` helpers are whole-mirror
//! snapshots kept for tests.

#![forbid(unsafe_code)]

mod chunk_index;
mod chunk_list;
mod error;
mod faceted;
mod forward_index;
mod normalised_value;
mod tag_bitmap_page;
mod tag_index;
mod tag_store;
mod terms;

pub use {
    chunk_index::{
        CHUNK_INDEX_LEAF_ENTRY_SIZE, CHUNK_INDEX_VALUE_SIZE, ChunkHashKey, ChunkIndex,
        ChunkIndexLeafEntry, ChunkIndexValue,
    },
    chunk_list::{
        CHUNK_LIST_ENTRY_SIZE, CHUNK_PARAMS_RECORD_SIZE, ChunkListEntry,
        ChunkParamsRecord,
    },
    error::IndexError,
    faceted::{FacetCount, FacetedExplorer},
    forward_index::{
        ForwardIndex, ForwardIndexKey, LEAF_ENTRY_INLINE_SPILL_THRESHOLD,
        LEAF_ENTRY_SPILL_FLAG, LEAF_ENTRY_TOTAL_MASK, LeafEntry, LeafEntryBody,
        PACKED_ASSERTION_SIZE, PACKED_ASSERTION_KIND_ATTR, PACKED_ASSERTION_KIND_RELATION,
        PACKED_ASSERTION_KIND_TAG, PACKED_ASSERTION_ORIGIN_DIRECT,
        PACKED_ASSERTION_ORIGIN_MATERIALIZED, PackedAssertion,
    },
    normalised_value::{NORMALISED_VALUE_LEN, NormalisedValue},
    tag_bitmap_page::{
        TAG_BITMAP_PAGE_FORMAT_VERSION, TAG_BITMAP_PAGE_MAX_BYTES, TAG_BITMAP_PAGE_SIZE,
        TagBitmapPage, TagBitmapPageError,
    },
    tag_index::{TAG_INDEX_LEAF_ENTRY_SIZE, TagIndex, TagIndexKey, TagIndexLeafEntry, TagStoreKind},
    tag_store::TagStore,
    terms::{
        DICT_ENTRY_SIZE, DICT_FLAG_EXACT, DICT_FLAG_HAS_ROLLUP, DICT_FLAG_INLINE,
        DICT_FLAG_TERM_SET, DICT_FLAG_WHITEOUT, DictEntry, DictKey, FIRST_ALLOCATED_TERM_ID,
        INLINE_POSTINGS_MAX, TERM_FLAG_OUT_OF_LINE, TERM_KIND_ATTR, TERM_KIND_NGRAM,
        TERM_KIND_RELATION, TERM_KIND_ROLLUP, TERM_KIND_TAG, TERM_RECORD_HEAD_SIZE, TermIndex,
        TermRecordHead,
    },
};

// Re-export a few hot deps so callers don't have to depend on them directly.
pub use roaring::RoaringBitmap;
