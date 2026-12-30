//! `mimisbrunnr-storage` — on-disk wire layouts and the device-level access
//! primitives that read and write them.
//!
//! Implements:
//!
//! - FORMAT-DESIGN§1 — block headers, kind enumerations, the XXH3-64 block
//!   checksum, B+ tree node and
//!   sorted-run envelopes (structs only — see crate docs for deferred items).
//! - ENGINE-DESIGN§1 — superblock with its checkpoint hint, the root list, zone map.
//! - ALLOCATION-DESIGN§1 (partial) — bucket alloc record, data-type enum, generation
//!   check, each disk's `BucketAllocTable`.
//!
//! Not yet implemented: journaled trees over split trees (BTREE13), encryption ciphers (ENCRYPTION1, ENCRYPTION4); zones and
//! `ZoneMap` are retired in favour of bucket placement (TODO(ENGINE4)).

mod addressing;
mod alloc;
mod allocator;
mod block;
mod block_device;
mod btree;
mod checksum;
mod error;
mod file_device;
mod freespace;
mod journal_pin;
mod memory_device;
mod node_ptr;
pub mod page_region;
mod pod;
mod preamble;
pub mod region;
mod chunk_params;
mod root_list;
mod root_pointer;
mod superblock;
mod zone_map;

pub use {
    addressing::{
        DiskAddressing, MAX_BUCKET_SIZE_LOG2, bucket_relative_byte_offset, split_byte_offset,
    },
    node_ptr::{MAX_METADATA_REPLICAS, NODE_PTR_COPY_SIZE, NodePtr, ReplicaRead},
    alloc::{
        BUCKET_ALLOC_ENTRY_SIZE, BUCKET_ALLOC_REGION_SIZE, BUCKET_ALLOC_REGION_SIZE_LOG2, BUCKET_FLAG_NEEDS_DISCARD,
        BucketAllocEntry, BucketAllocTable,
        BucketKind, LIVE_SECTORS_MAX,
    },
    allocator::{BucketAllocator, OpenBucket, WritePoints},
    block::{
        BLOCK_FLAG_CONTINUATION, BLOCK_FLAG_ENCRYPTED, BLOCK_PREAMBLE_MAGIC_BLOCK,
        BLOCK_PREAMBLE_MAGIC_BTREE, BLOCK_SIZE, BLOCK_SIZE_LOG2, BlockHeader, BlockKind,
        BlockPreamble, BtreeKind,
    },
    checksum::{Checksum64, checksum64},
    block_device::BlockDevice,
    btree::{
        LeafFill, LoadedNode, NodePlacer, PlacedNode, WrittenNode, rewrite_path, tree_entries, tree_lookup,
        tree_node_count, write_tree,
    },
    region::{BTREE_NODE_FLAG_HEAD_OF_CHAIN, BtreeNodeHeader},
    journal_pin::JournalPin,
    error::StorageError,
    file_device::FileBlockDevice,
    memory_device::MemoryDevice,
    freespace::{
        FREESPACE_LRU_REGION_SIZE, FreespaceLru, FreespaceLruKey,
    },
    pod::{read_aligned, view, view_slice},
    preamble::{
        LAYOUT_VERSION, MAGIC_JOURNAL_SET, MAGIC_PAGE_RUN_INDEX, MAGIC_REGION, MAGIC_RUN_INDEX,
        MAGIC_SUPERBLOCK, Preamble, Structure,
    },
    chunk_params::{CHUNK_PARAMS_RECORD_SIZE, ChunkParamsRecord},
    root_list::{IdKind, RootEntry, RootList, RootListHead},
    root_pointer::{BlobRef, BlockRef},
    superblock::{CheckpointHint, JOURNAL_BUCKETS_MAX, SUPERBLOCK_MAGIC_FULL, Superblock, SuperblockIdentity},
    zone_map::{ZoneExtent, ZoneMap, ZoneMapEntry},
};
