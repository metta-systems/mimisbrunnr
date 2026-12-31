//! `mimisbrunnr-pool` — multi-disk pool management.
//!
//! Implements:
//!
//! - SPECIFICATION-DESIGN§8 — pool topology, semantic placement rules, disk operations.
//! - POOL-DESIGN§1.1 — disk descriptors in their tree; POOL-DESIGN§1.2 — the pool state record.
//! - A pool's devices named by the host ([`DeviceSpec`]: path, `#partition`, `@range`) and
//!   recognised by their superblocks; nothing in the pool names a host path.
//!
//! The logical enums (`MediaType`, `StorageTier`, `DiskState`, `PlacementRule`, `ChunkParams`,
//! `ChunkingAlgo`) live in `mimisbrunnr-types`; this crate owns the on-disk byte layouts and
//! the live `PoolManager` orchestrator.

#![forbid(unsafe_code)]

mod device;
mod disk;
mod error;
mod placement;
mod state;
mod tier;

pub use {
    device::{DevicePart, DeviceSpec, partition_extent},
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
    tier::{
        AdministrativeState, DiskRuntime, DiskSetup, DiskStatus, LEGACY_BLOB_OFFSET, LEGACY_BLOB_ROOM, PoolManager, PoolSetup, PoolStatus, uuid_v4,
        TierBreakdown,
    },
};
