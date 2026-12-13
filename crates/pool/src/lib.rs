//! `mimisbrunnr-pool` — multi-disk pool management.
//!
//! Implements:
//!
//! - SPECIFICATION-DESIGN§8 — pool topology, semantic placement rules, disk operations.
//! - POOL-DESIGN§1.1 — disk descriptors in their tree; POOL-DESIGN§1.2 — the pool state record.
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
mod state;
mod tier;

pub use {
    config::{DiskConfigEntry, PoolConfig},
    disk::{DISK_FLAG_ROTATIONAL, DiskDescriptor, DiskDescriptorHead, DiskDescriptorSet},
    error::PoolError,
    placement::{
        PLACEMENT_RULE_RECORD_VERSION, PLACEMENT_RULES_REGION_SIZE, PlacementRuleSet, decode_rule,
        encode_rule,
    },
    state::{
        ERROR_LOG_CAPACITY, ErrorEntry, POOL_STATE_RECORD_VERSION, PoolState, PoolStateRecord, RECONCILE_AC_ONLY,
        RECONCILE_COPYGC, RECONCILE_REPAIR, RECONCILE_TIERING,
    },
    tier::{DiskRuntime, DiskStatus, INDEX_AREA_LENGTH, INDEX_AREA_OFFSET, PoolManager, PoolStatus, TierBreakdown},
};
