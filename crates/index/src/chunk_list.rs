//! Per-object chunk recipe entries (INDEX-DESIGN§4.3). The chunk-boundary parameters, the
//! `ChunkParamsRecord`, live in `mimisbrunnr-storage`, below both the content locator and the
//! pool state record.
//!
//! TODO(BLOB3): `ChunkListEntry` gives way to the content map
//! (METADATA-DESIGN§1.3): one shared `ContentMap` tree keyed
//! `(oid, end_offset, snapshot)` whose values are 88-byte `ChunkEntry`s
//! (hash, lengths, flags, replicas and generation tags), the same for every
//! chunk; `ChunkIndex` becomes a dedup lookup from hash to one holder.

use {
    bytemuck::{Pod, Zeroable},
    static_assertions::const_assert_eq,
};

/// Size in bytes of [`ChunkListEntry`] (40).
pub const CHUNK_LIST_ENTRY_SIZE: usize = 40;

/// On-disk per-chunk recipe entry. INDEX-DESIGN§4.3.
///
/// Layout:
///
/// ```text
/// [0..32]  chunk_hash  [u8; 32]   (BLAKE3 of plaintext, indexes ChunkIndex)
/// [32..36] length      u32        (plaintext length of this chunk)
/// [36..40] flags       u32        (reserved — e.g. inline-tiny-chunk hint)
/// ```
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Debug, PartialEq, Eq)]
pub struct ChunkListEntry {
    pub chunk_hash: [u8; 32], // [0..32]
    pub length: u32,          // [32..36]
    pub flags: u32,           // [36..40]
}

const_assert_eq!(core::mem::size_of::<ChunkListEntry>(), CHUNK_LIST_ENTRY_SIZE);
