//! `mimisbrunnr-index` — forward / tag / term / chunk indices.
//!
//! Implements the on-disk *struct shapes* and the in-memory mirror shapes
//! pinned by INDEX-DESIGN§2 (Forward Index), INDEX-DESIGN§3 (postings), INDEX-DESIGN§4 (term
//! dictionary and table, chunk index) and ENGINE-DESIGN§2 (in-memory mirrors). The live
//! BTREE-DESIGN§1 B+ tree backing is **out of scope for this phase** — every persistent
//! structure here exposes serialise/deserialise helpers based on CBOR
//! (`ciborium`) so the engine can treat them as opaque blobs in the index
//! zone until BTREE-DESIGN§1 is wired up properly.
//!
//! Public surface:
//!
//! - On-disk wire structs (`ForwardHead`, `ForwardOverflowHeader`,
//!   `DictEntry`, `TermRecordHead`, `ContainerHead`, `ChunkParamsRecord`,
//!   `ChunkListEntry`, `ChunkIndexLeafEntry`).
//! - `NormalisedValue` — order-preserving 16-byte encoding of `Value`.
//! - In-memory mirrors:
//!   - `TermIndex` (tag and attribute terms with their postings), `ForwardIndex`, `ChunkIndex`.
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
mod live_tree;
mod normalised_value;
mod postings;
mod sequences;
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
    live_tree::LiveTree,
    forward_index::{
        ANNOTATION_FLAG_OUT_OF_LINE, FORWARD_FLAG_OVERFLOW, FORWARD_FLAG_WHITEOUT, FORWARD_HEAD_SIZE,
        FORWARD_INLINE_MAX, FORWARD_OVERFLOW_HEADER_SIZE, ForwardEntry, ForwardHead, ForwardIndex,
        ForwardIndexKey, ForwardOverflowHeader,
    },
    normalised_value::{NORMALISED_VALUE_LEN, NormalisedValue},
    postings::{
        CONTAINER_ARRAY, CONTAINER_BITMAP, CONTAINER_HEAD_SIZE, CONTAINER_RUN, CONTAINER_WHITEOUT,
        ContainerHead, PostingsArea, PostingsKey, decode_container, encode_container,
    },
    sequences::{SEQUENCE_SPACING, SequenceIndex, SequenceKey, encode_score},
    terms::{
        DICT_ENTRY_SIZE, DICT_FLAG_EXACT, DICT_FLAG_HAS_ROLLUP, DICT_FLAG_INLINE,
        DICT_FLAG_TERM_SET, DICT_FLAG_WHITEOUT, DictEntry, DictKey, FIRST_ALLOCATED_TERM_ID,
        INLINE_POSTINGS_MAX, TERM_FLAG_OUT_OF_LINE, TERM_KIND_ATTR, TERM_KIND_NGRAM,
        TERM_KIND_RELATION, TERM_KIND_ROLLUP, TERM_KIND_TAG, TERM_RECORD_HEAD_SIZE, Rollup, TermIndex,
        TermRecordHead,
    },
};

// Re-export a few hot deps so callers don't have to depend on them directly.
pub use roaring::{RoaringBitmap, RoaringTreemap};
