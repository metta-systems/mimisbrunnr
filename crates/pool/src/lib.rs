//! `mimisbrunnr-pool` — multi-disk pool management.
//!
//! Implements:
//!
//! - SPECIFICATION-DESIGN§8 — pool topology, semantic placement rules, disk operations.
//! - POOL-DESIGN§1 — `PoolStateRoot` (4 KiB), `DiskDescriptorOnDisk` (256 B)
//!   wire layouts.
//! - SPECIFICATION-DESIGN§15 — per-pool TOML configuration (`pool.toml`).
//!
//! The logical enums (`MediaType`, `StorageTier`, `DiskState`, the logical
//! `DiskDescriptor`, `PlacementRule`, `ChunkParams`, `ChunkingAlgo`) live in
//! `mimisbrunnr-types`; this crate owns only the on-disk byte layout, the
//! human-edited TOML config, and the live `PoolManager` orchestrator.

#![forbid(unsafe_code)]

mod config;
mod disk;
mod error;
mod placement;
mod pool;
mod tier;

pub use {
    config::{DiskConfigEntry, PoolConfig},
    disk::{DISK_DESCRIPTOR_ON_DISK_SIZE, DISK_PATH_INLINE_LEN, DiskDescriptorOnDisk},
    error::PoolError,
    placement::{
        PLACEMENT_RULE_RECORD_VERSION, PLACEMENT_RULES_REGION_SIZE, PlacementRuleSet, decode_rule,
        encode_rule,
    },
    pool::{
        DISKS_OVERFLOW_REGION_SIZE, POOL_STATE_ROOT_INLINE_DISKS, POOL_STATE_ROOT_SIZE,
        PoolStateRoot, flush_disks_overflow_to_region, load_disks_overflow_from_region,
    },
    tier::{DiskRuntime, INDEX_AREA_LENGTH, INDEX_AREA_OFFSET, PoolManager, PoolStatus, TierBreakdown},
};
