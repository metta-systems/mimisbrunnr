//! [`DiskEngine`] — persistent wrapper around [`Engine`] (SPECIFICATION-DESIGN§15).
//!
//! Glues the in-memory engine to:
//!
//! - the per-disk [`Wal`] (writes every mutation as a `WalOp` entry),
//! - the primary disk's [`Superblock`] (the checkpoint hint, written on clean unmount; a
//!   checkpoint commits its root through the journal),
//! - a [`PoolManager`] (multi-disk lifecycle).
//!
//! ## Index persistence layout
//!
//! The named trees (chunk index, term dictionary and table, forward index, sequences,
//! object table, ontology, subscriptions, backpointers, placement rules) live in 256 KiB
//! BTREE-DESIGN§1 regions allocated from the buckets after the index zone's fixed areas
//! and named by the root's slots (ENGINE-DESIGN§1.2). The fixed areas hold what is not
//! yet allocated, with the remaining state (oplog, path contexts, scalar bookkeeping)
//! in a length-prefixed CBOR blob:
//!
//! ```text
//! [zone.offset + 768 KiB]            Postings root region     (256 KiB)
//! [zone.offset + 2560 KiB]           BucketAllocTable region  (256 KiB)
//! [zone.offset + 2816 KiB]           FreespaceLru region      (256 KiB)
//! [zone.offset + 3072 KiB]           Legacy CBOR blob         (MIXI magic + u32 len + CBOR)
//! [zone.offset + 4 MiB]              Postings leaf area       (15 × 256 KiB)
//! [zone.offset + 8 MiB]              Forward overflow area    (32 × 256 KiB)
//! [zone.offset + 16 MiB]             end of the fixed areas
//! ```
//!
//! These fixed offsets give way to allocator placement in ENGINE4.
//!
//! Per ALLOCATION-DESIGN§1.2 / ALLOCATION-DESIGN§1.4 the bucket alloc table and freespace LRU
//! are actually **per-disk** B+ trees rooted at
//! `DiskDescriptorOnDisk.{buckets_root, freespace_root}`. For now both
//! are one pool-scoped region in the index zone; the wire
//! keys already carry `disk_id` so the per-disk split (ALLOCATION4,
//! ALLOCATION5) is a layout-only change with no on-disk format break. The
//! `RootPointer` does **not** gain `bucket_alloc_root` /
//! `freespace_lru_root` slots — per spec those fields live on the
//! per-disk descriptor, not on the pool-wide root pointer.
//!
//! The legacy blob now carries only:
//!
//! - `oplog` (not yet migrated; ENGINE6),
//! - `unix_paths` (the in-memory Unix view, `mimisbrunnr-unix::PathProjection`;
//!   replaced by the hierarchical `unix-path` key in UNIX1),
//! - scalar bookkeeping (`next_oid_local`, `next_tag_id`,
//!   `last_applied_lsn`),
//! - the transient `blobs: HashMap<u64, Vec<u8>>` (replaced by the real
//!   blob zone in BLOB1, BLOB2 and BLOB6).
//!
//! Pools formatted before the region layout above (when every index
//! lived in the CBOR blob) are **not** supported; recreate them.
//!
//! TODO(ENGINE6): migrate `oplog` to its own region (or fold
//! its content into a new `BtreeKind` slot once one is allocated). After
//! that the legacy blob can be retired entirely modulo the few scalars,
//! which can move to the superblock.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use ciborium::{de::from_reader, ser::into_writer};
use log::trace;
use mimisbrunnr_index::{ChunkIndex, ForwardIndex, PostingsArea, SequenceIndex, TermIndex};
use mimisbrunnr_meta::{BackpointerTable, ObjectTable};

/// Fixed areas within the index zone; the named trees' regions are allocated from the blob
/// zone's buckets instead ([`region_placer`]). TODO(ENGINE4): these go with the zones.
pub(crate) const POSTINGS_ROOT_REGION_OFFSET: u64 = 768 * 1024;
/// See [`POSTINGS_ROOT_REGION_OFFSET`].
pub(crate) const BUCKET_ALLOC_REGION_OFFSET: u64 = 2560 * 1024;
/// See [`POSTINGS_ROOT_REGION_OFFSET`].
pub(crate) const FREESPACE_LRU_REGION_OFFSET: u64 = 2816 * 1024;
/// See [`POSTINGS_ROOT_REGION_OFFSET`].
pub(crate) const LEGACY_CBOR_BLOB_OFFSET: u64 = 3072 * 1024;
/// The postings tree's leaf regions (INDEX-DESIGN§3.1), after the legacy CBOR blob.
pub(crate) const POSTINGS_LEAF_AREA_OFFSET: u64 = 4 * 1024 * 1024;
/// Number of 256 KiB leaf regions in the postings leaf area (3.75 MiB).
pub(crate) const POSTINGS_LEAF_AREA_REGIONS: usize = 15;

/// Where the postings tree lives: its root at `postings_root`, its leaves in
/// the fixed leaf area.
fn postings_area(
    addressing: DiskAddressing,
    zone_offset: u64,
    root: &mimisbrunnr_storage::RootPointer,
) -> Result<PostingsArea, EngineError> {
    Ok(PostingsArea {
        addressing,
        root_offset: block_ref_offset(root.postings_root, addressing)?,
        leaf_area_offset: zone_offset + POSTINGS_LEAF_AREA_OFFSET,
        leaf_area_regions: POSTINGS_LEAF_AREA_REGIONS,
    })
}
/// ForwardIndex per-object `ForwardOverflowRegion` chains
/// live in this area. Sits after the tag bitmap area. Each slot holds
/// one 256 KiB `ForwardOverflowRegion`, chained via the trailing
/// `next_page: BlockRef` slot. Sized to
/// [`FORWARD_OVERFLOW_AREA_REGIONS`] regions (8 MiB).
pub(crate) const FORWARD_OVERFLOW_AREA_OFFSET: u64 = 8 * 1024 * 1024;
/// Number of 256 KiB slots in the forward-overflow area.
pub(crate) const FORWARD_OVERFLOW_AREA_REGIONS: usize = 32;
/// 256 KiB region size — matches `Superblock.btree_node_size_log2 = 18`.
pub(crate) const REGION_SIZE: u64 = 256 * 1024;
/// The end of the last fixed area in the index zone: the forward-overflow area.
const FIXED_AREAS_END: u64 = FORWARD_OVERFLOW_AREA_OFFSET + FORWARD_OVERFLOW_AREA_REGIONS as u64 * REGION_SIZE;

/// The primary disk's addressing: its id and `Superblock.bucket_size_log2`,
/// which turn the index zone's byte offsets into bucket-relative
/// [`BlockRef`]s and back (ENGINE-DESIGN§1.3).
fn primary_addressing(superblock: &Superblock) -> DiskAddressing {
    DiskAddressing::new(superblock.disk_id, superblock.bucket_size_log2)
}

/// Where trees' regions are allocated on the primary disk: the buckets after the index zone's
/// fixed areas (the journal and those areas precede them), short of the last bucket, which
/// holds a superblock copy. Nothing else writes there: the metadata and blob zones are unused.
// TODO(ENGINE4): every bucket past the bootstrap ones, once the zones retire.
#[derive(Clone, Copy)]
struct RegionGeometry {
    addressing: DiskAddressing,
    first_bucket: u32,
    end_bucket: u32,
}

impl RegionGeometry {
    fn of(superblock: &Superblock) -> Self {
        let bucket_size = 1u64 << superblock.bucket_size_log2;
        let fixed_areas_end = superblock.index_zone.offset + FIXED_AREAS_END;
        let last_bucket = superblock.device_capacity.saturating_sub(BLOCK_SIZE as u64) / bucket_size;
        Self {
            addressing: primary_addressing(superblock),
            first_bucket: u32::try_from(fixed_areas_end.div_ceil(bucket_size)).unwrap_or(u32::MAX),
            end_bucket: u32::try_from(last_bucket).unwrap_or(u32::MAX),
        }
    }

    fn allocator<'a>(&self, table: &'a mut BucketAllocTable) -> BucketAllocator<'a> {
        let addressing = self.addressing;
        BucketAllocator::new(table, addressing.disk_id, addressing.bucket_size_log2, self.first_bucket, self.end_bucket)
    }
}

/// A placer allocating each fresh region from `table` through `write_points`, at
/// `created_lsn`, and recording it in `placed` by its tree's kind (ENGINE-DESIGN§1.2).
fn region_placer<'a>(
    table: &'a mut BucketAllocTable,
    write_points: &'a mut WritePoints,
    placed: &'a mut BTreeMap<u16, PlacedRegion>,
    geometry: RegionGeometry,
    created_lsn: u64,
) -> impl FnMut(&RegionParams) -> Result<(u64, u64), mimisbrunnr_storage::StorageError> + 'a {
    move |params: &RegionParams| {
        let addressing = geometry.addressing;
        let block_ref = geometry.allocator(table).alloc_region(write_points, BucketKind::Node, params.region_size_log2)?;
        // A region placed and replaced before any root reached it is closed, never live.
        placed.insert(params.kind as u16, PlacedRegion { block_ref, size_log2: params.region_size_log2 });
        Ok((addressing.block_offset(&block_ref)?, created_lsn))
    }
}

/// A region allocated for a tree since the last checkpoint.
#[derive(Clone, Copy)]
struct PlacedRegion {
    block_ref: BlockRef,
    size_log2: u8,
}

/// The root slot naming the tree of `kind`, for the trees whose regions are allocated.
fn root_slot(root: &mut mimisbrunnr_storage::RootPointer, kind: u16) -> Option<&mut BlockRef> {
    use mimisbrunnr_storage::BtreeKind;
    Some(match kind {
        kind if kind == BtreeKind::ChunkIndex as u16 => &mut root.chunk_index_root,
        kind if kind == BtreeKind::TermDictionary as u16 => &mut root.term_dictionary_root,
        kind if kind == BtreeKind::TermTable as u16 => &mut root.term_table_root,
        kind if kind == BtreeKind::Forward as u16 => &mut root.forward_index_root,
        kind if kind == BtreeKind::Sequences as u16 => &mut root.sequences_root,
        kind if kind == BtreeKind::ObjectTable as u16 => &mut root.object_table_root,
        kind if kind == BtreeKind::Ontology as u16 => &mut root.ontology_root,
        kind if kind == BtreeKind::Subscriptions as u16 => &mut root.subscriptions_root,
        kind if kind == BtreeKind::Backpointer as u16 => &mut root.backpointer_root,
        kind if kind == BtreeKind::PlacementRules as u16 => &mut root.placement_rules_root,
        _ => return None,
    })
}

/// Byte offset on the primary disk of the tree a root slot names. A slot
/// naming another disk fails with [`StorageError::CrossDiskBlockRef`].
///
/// [`StorageError::CrossDiskBlockRef`]: mimisbrunnr_storage::StorageError::CrossDiskBlockRef
fn block_ref_offset(block_ref: BlockRef, addressing: DiskAddressing) -> Result<u64, EngineError> {
    Ok(addressing.block_offset(&block_ref)?)
}

/// The committed root (JOURNAL-DESIGN§1.5): the newest `Checkpoint` entry the journal holds at
/// or after the superblock's `hint`, or the hint itself when there is none. A clean unmount
/// leaves the hint at the newest checkpoint and no entries after it.
// TODO(ENGINE12): the hint names the checkpoint's jset, read alone on a clean mount.
fn find_committed_root(
    wal: &Wal,
    device: &dyn BlockDevice,
    hint: &mimisbrunnr_storage::RootPointer,
) -> Result<mimisbrunnr_storage::RootPointer, EngineError> {
    let mut root = *hint;
    for entry in wal.entries_from(device, hint.lsn)? {
        if entry.op_kind != WalOpKind::Checkpoint as u8 {
            continue;
        }
        if let WalOp::Checkpoint(checkpoint) = WalOp::decode(WalOpKind::Checkpoint, &entry.payload)? {
            root = checkpoint.root_pointer;
            root.lsn = entry.lsn;
            root.recompute_crc();
        }
    }
    Ok(root)
}

/// Name the fixed postings area in `root`; every other tree slot is the `BlockRef` of a region
/// allocated for it, or zero for a tree not yet written.
fn seed_root_pointer(
    root: &mut mimisbrunnr_storage::RootPointer,
    addressing: DiskAddressing,
    zone_offset: u64,
) -> Result<(), EngineError> {
    root.postings_root = addressing.block_ref(zone_offset + POSTINGS_ROOT_REGION_OFFSET, 1)?;
    Ok(())
}
use mimisbrunnr_cache::BlockCache;
use mimisbrunnr_ontology::{CompiledModule, InstallResult, OntologyModule, OntologyState, ScrubPolicy};
use mimisbrunnr_pool::{DiskConfigEntry, PlacementRuleSet, PoolConfig, PoolManager, PoolStatus};
use mimisbrunnr_storage::{
    BLOCK_SIZE, BlockDevice, BlockRef, BucketAllocTable, BucketAllocator, BucketKind, DiskAddressing, FileBlockDevice, FreespaceLru,
    Superblock, WritePoints, region::RegionParams,
};
use std::collections::BTreeMap;
use mimisbrunnr_types::{
    ChangeInterest, DiskId, ObjectId, Query, SubscriptionId, TagId, Value,
};
use mimisbrunnr_unix::PathProjection;
use mimisbrunnr_journal::{Checkpoint, Durability, OntologyDelete, OntologyPut, Wal, WalOp, WalOpKind};
use mimisbrunnr_watch::{Retention, SubscriptionEngine};
use serde::{Deserialize, Serialize};

use crate::{
    Engine, EngineError, IndexNode, OpKind, OpLog,
    engine::BlobWriteResult,
    wal_proj::{project_op, replay_wal_op},
};

/// The primary disk seen through the block cache.
pub type PrimaryDevice = BlockCache<Arc<FileBlockDevice>>;

/// Blocks the host's cache holds by default: 64 MiB.
pub const HOST_CACHE_BLOCKS: usize = 16 * 1024;

/// The installer of the core ontology a pool is created with.
const CORE_INSTALLER: &str = "system";

fn cached(device: Arc<FileBlockDevice>) -> Arc<PrimaryDevice> {
    Arc::new(BlockCache::new(device, HOST_CACHE_BLOCKS))
}

/// Magic prefix for the index-zone CBOR blob; lets us tell a fresh
/// (all-zero) zone from a corrupted payload.
const INDEX_BLOB_MAGIC: u32 = 0x4D49_5849; // "MIXI"

/// Snapshot status reported by [`DiskEngine::status`].
#[derive(Debug, Clone)]
pub struct EngineStatus {
    pub pool: PoolStatus,
    pub object_count: usize,
    pub tag_count: usize,
    pub term_count: usize,
    pub chunk_count: usize,
    pub forward_objects: usize,
    pub oplog_len: usize,
    pub wal_next_lsn: u64,
    pub last_checkpoint_lsn: u64,
}

/// Persistent engine.
pub struct DiskEngine {
    pub engine: Engine,
    /// In-memory blob store keyed by `oid_local` (the bottom 48 bits of the
    /// `ObjectId`). Kept in RAM until the blob zone lands (BLOB1, BLOB6);
    /// only the metadata round-trips through the pool.
    pub blobs: HashMap<u64, Vec<u8>>,
    pub pool: PoolManager,
    /// The primary disk read through the block cache (ENGINE-DESIGN§2.1).
    pub primary_device: Arc<PrimaryDevice>,
    pub superblock: Superblock,
    pub wal: Wal,
    pub config: PoolConfig,
    pub config_path: PathBuf,
    /// `true` when constructed via [`DiskEngine::open_read_only`]. Every
    /// mutation method (`create_object`, `add_tag`, `checkpoint`, …) returns
    /// [`EngineError::ReadOnly`] in this mode.
    read_only: bool,
    /// Wakes the embedder's driver when the journal enters the aggressive band.
    pub(crate) pressure_hook: Option<Box<dyn Fn() + Send + Sync>>,
    /// Tree bytes node flushes wrote since the last checkpoint (JOURNAL-DESIGN§1.5).
    pub(crate) flushed_bytes_since_checkpoint: u64,
    /// The bucket each region kind is being allocated from (ALLOCATION-DESIGN§1.5); in memory.
    write_points: WritePoints,
    /// The regions trees moved to since the last checkpoint, by tree kind: the next root's.
    placed: BTreeMap<u16, PlacedRegion>,
    /// The committed root: the newest durable `Checkpoint` entry's (JOURNAL-DESIGN§1.5). The
    /// superblock holds it only as of the last clean unmount, as the hint mount starts from.
    root: mimisbrunnr_storage::RootPointer,
}

// ---------- Index-zone CBOR blob shape ----------

#[derive(Debug, Serialize, Deserialize)]
struct IndexBlob {
    // Forward / tag / range / chunk / kv indices, the
    // object table, and the ontology /
    // subscriptions modules live in dedicated 256 KiB BTREE-DESIGN§1
    // B+ tree regions; their bytes are not carried here.
    unix_paths_bytes: Vec<u8>,
    oplog_bytes: Vec<u8>,
    next_oid_local: u64,
    next_tag_id: u32,
    last_applied_lsn: u64,
    blobs: HashMap<u64, Vec<u8>>,
}

impl DiskEngine {
    // -------------------------------------------------------------------
    // Construction.
    // -------------------------------------------------------------------

    /// Format a new pool, initialise the engine on top of it, and install the core ontology.
    pub fn create(config: PoolConfig, config_path: PathBuf) -> Result<Self, EngineError> {
        trace!("DiskEngine::create config_path={}", config_path.display());
        // 1. Create + format every disk in the pool.
        let pool = PoolManager::create(config.clone())?;
        // 2. Open primary disk's runtime view.
        let primary_id = config
            .primary()
            .ok_or(EngineError::Pool(mimisbrunnr_pool::PoolError::EmptyPool))?
            .id;
        let primary_dev = cached(
            pool.runtime(primary_id)
                .ok_or(EngineError::Pool(mimisbrunnr_pool::PoolError::DiskNotFound(primary_id)))?
                .device
                .clone(),
        );

        // 3. Read the superblock written by `PoolManager::create`.
        let mut superblock = Superblock::open(primary_dev.as_ref())?;
        // 4. Start the journal in the superblock's journal buckets.
        let wal = Wal::format(
            primary_dev.as_ref(),
            superblock.bucket_size_log2,
            superblock.journal_buckets(),
        )?;

        // 5. Build empty engine.
        let engine = Engine::new(config.node_id);

        // 6. Populate the initial `RootPointer`.
        //
        // Per ENGINE-DESIGN§1.2, every B+ tree root is anchored as a `BlockRef`
        // in the active `RootPointer`. The trees are empty: their slots stay
        // zero until a checkpoint writes each to a region allocated for it.
        let zone_offset = superblock.index_zone.offset;
        let active = *superblock.active_root_pointer();
        let mut new_root = active;
        new_root.seq = active.seq.saturating_add(1);
        new_root.lsn = 0; // no journal entry is reflected yet: replay takes every one
        seed_root_pointer(&mut new_root, primary_addressing(&superblock), zone_offset)?;
        superblock.commit_root(primary_dev.as_ref(), new_root)?;

        // 7. Persist the pool config to TOML.
        config.save_toml(&config_path)?;

        let mut disk_engine = Self {
            engine,
            blobs: HashMap::new(),
            pool,
            primary_device: primary_dev,
            superblock,
            wal,
            config,
            config_path,
            read_only: false,
            pressure_hook: None,
            flushed_bytes_since_checkpoint: 0,
            write_points: WritePoints::new(),
            placed: BTreeMap::new(),
            root: new_root,
        };
        // 8. Every pool starts with the core ontology (ONTOLOGY-DESIGN "Modules").
        disk_engine.install_compiled_module(mimisbrunnr_ontology::core_module()?, CORE_INSTALLER, Durability::Sync)?;
        Ok(disk_engine)
    }

    /// Open an existing pool, replay the WAL, restore index state.
    pub fn open(config_path: &Path) -> Result<Self, EngineError> {
        trace!("DiskEngine::open config_path={}", config_path.display());
        let config = PoolConfig::load_toml(config_path)?;
        let pool = PoolManager::open(config.clone())?;
        let primary_id = config
            .primary()
            .ok_or(EngineError::Pool(mimisbrunnr_pool::PoolError::EmptyPool))?
            .id;
        let primary_dev = cached(
            pool.runtime(primary_id)
                .ok_or(EngineError::Pool(mimisbrunnr_pool::PoolError::DiskNotFound(primary_id)))?
                .device
                .clone(),
        );

        let superblock = Superblock::open(primary_dev.as_ref())?;
        let mut wal = Wal::open(
            primary_dev.as_ref(),
            superblock.bucket_size_log2,
            superblock.journal_buckets(),
        )?;
        let root = find_committed_root(&wal, primary_dev.as_ref(), superblock.active_root_pointer())?;
        // Later jsets name it as the oldest replay needs, though the journal's last ones may not.
        wal.checkpoint(root.lsn)?;

        let mut engine = Engine::new(config.node_id);

        let zone_offset = superblock.index_zone.offset;

        // 1a. The trees the committed root names.
        load_all_regions(&mut engine, &primary_dev, primary_addressing(&superblock), zone_offset, &root)?;

        // 1b. Restore everything else from the legacy CBOR blob (if any).
        let index_blob = read_index_blob(primary_dev.as_ref(), &superblock)?;
        let mut blobs: HashMap<u64, Vec<u8>> = HashMap::new();
        if let Some(blob) = index_blob {
            blobs = blob.blobs.clone();
            apply_index_blob(&mut engine, blob);
        }

        let mut de = Self {
            engine,
            blobs,
            pool,
            primary_device: primary_dev,
            superblock,
            wal,
            config,
            config_path: config_path.to_path_buf(),
            read_only: false,
            pressure_hook: None,
            flushed_bytes_since_checkpoint: 0,
            write_points: WritePoints::new(),
            placed: BTreeMap::new(),
            root,
        };

        // 2. Replay WAL entries past the last applied LSN.
        de.replay_wal()?;
        de.load_placement_rules()?;
        Ok(de)
    }

    /// Open the pool for **read-only** inspection.
    ///
    /// The primary device is opened via
    /// [`FileBlockDevice::open_read_only`] and the journal via
    /// [`Wal::open_read_only`], so any stray write attempts fail at the device
    /// or WAL layer with the corresponding `ReadOnly` error.
    ///
    /// Compared to [`DiskEngine::open`], this constructor:
    ///
    /// - never writes back to the index zone (no `save_index_state`);
    /// - never persists `pool.toml`;
    /// - replays the WAL **only against the in-memory engine** — that replay
    ///   doesn't touch the disk, so a read-only WAL is fine. WAL entries that
    ///   would otherwise still be present after the in-memory replay remain
    ///   on disk; we don't trim them;
    /// - sets `read_only = true`, so every mutation method returns
    ///   [`EngineError::ReadOnly`].
    pub fn open_read_only(config_path: &Path) -> Result<Self, EngineError> {
        trace!(
            "DiskEngine::open_read_only config_path={}",
            config_path.display()
        );
        let config = PoolConfig::load_toml(config_path)?;
        // The PoolManager uses RW devices internally — use it for reads of
        // the pool state root, but build our own read-only primary device for
        // the engine-side WAL/superblock/index work.
        let pool = PoolManager::open(config.clone())?;
        let primary_id = config
            .primary()
            .ok_or(EngineError::Pool(mimisbrunnr_pool::PoolError::EmptyPool))?
            .id;
        let primary_entry = config
            .disks
            .iter()
            .find(|d| d.id == primary_id)
            .ok_or(EngineError::Pool(
                mimisbrunnr_pool::PoolError::DiskNotFound(primary_id),
            ))?;
        let primary_dev = cached(Arc::new(FileBlockDevice::open_read_only(&primary_entry.path)?));

        let superblock = Superblock::open(primary_dev.as_ref())?;
        let wal = Wal::open_read_only(
            primary_dev.as_ref(),
            superblock.bucket_size_log2,
            superblock.journal_buckets(),
        )?;
        let root = find_committed_root(&wal, primary_dev.as_ref(), superblock.active_root_pointer())?;

        let mut engine = Engine::new(config.node_id);

        let zone_offset = superblock.index_zone.offset;

        // The trees the committed root names.
        load_all_regions(&mut engine, &primary_dev, primary_addressing(&superblock), zone_offset, &root)?;

        // Restore everything else from the legacy CBOR blob (if any).
        let index_blob = read_index_blob(primary_dev.as_ref(), &superblock)?;
        let mut blobs: HashMap<u64, Vec<u8>> = HashMap::new();
        if let Some(blob) = index_blob {
            blobs = blob.blobs.clone();
            apply_index_blob(&mut engine, blob);
        }

        let mut de = Self {
            engine,
            blobs,
            pool,
            primary_device: primary_dev,
            superblock,
            wal,
            config,
            config_path: config_path.to_path_buf(),
            read_only: true,
            pressure_hook: None,
            flushed_bytes_since_checkpoint: 0,
            write_points: WritePoints::new(),
            placed: BTreeMap::new(),
            root,
        };

        // Replay WAL entries past last_applied_lsn — purely in-memory; the
        // WAL is read-only so no on-disk side effects occur.
        de.replay_wal()?;
        de.load_placement_rules()?;
        Ok(de)
    }

    /// `true` if this engine was opened read-only.
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    // -------------------------------------------------------------------
    // Persistence: index zone (CBOR blob) and atomic root commit.
    // -------------------------------------------------------------------

    /// Append `node`'s pending changes to its region, or move it to a freshly allocated one
    /// (ENGINE-DESIGN§1.2); a move is recorded for the next checkpoint's root.
    fn write_node(&mut self, node: IndexNode) -> Result<(), EngineError> {
        let zone_offset = self.superblock.index_zone.offset;
        let active = self.root;
        let addressing = primary_addressing(&self.superblock);
        let shared: Arc<dyn BlockDevice> = Arc::clone(&self.primary_device) as _;
        let mut place = region_placer(
            &mut self.engine.bucket_alloc,
            &mut self.write_points,
            &mut self.placed,
            RegionGeometry::of(&self.superblock),
            self.wal.next_lsn(),
        );
        match node {
            IndexNode::Chunks => {
                self.engine.chunk_index.flush_to_region(&shared, &mut place)?;
            }
            IndexNode::Terms => {
                self.engine.terms.flush_to_regions(&shared, &mut place, postings_area(addressing, zone_offset, &active)?)?;
            }
            IndexNode::Forward => {
                self.engine.forward_index.flush_to_region(
                    &shared,
                    addressing,
                    &mut place,
                    zone_offset + FORWARD_OVERFLOW_AREA_OFFSET,
                    FORWARD_OVERFLOW_AREA_REGIONS,
                )?;
            }
            IndexNode::Sequences => {
                self.engine.sequences.flush_to_region(&shared, &mut place)?;
            }
        }
        Ok(())
    }

    /// Flush `node` apart from a checkpoint (JOURNAL-DESIGN§1.4): its journaled changes are
    /// made durable first, then appended as a run to its region, and its pin clears. A
    /// reopen before the next checkpoint loads the run and replays the journal over it;
    /// the term table carries the counter it was written with. Returns the bytes written.
    pub fn flush_node(&mut self, node: IndexNode) -> Result<u64, EngineError> {
        if self.read_only {
            return Err(EngineError::ReadOnly);
        }
        self.commit()?;
        let before = self.engine.node_blocks(node);
        self.write_node(node)?;
        if !self.placed.is_empty() {
            // The node moved: only a root naming its new region may let its pin go.
            self.checkpoint()?;
            return Ok(self.engine.node_blocks(node).saturating_sub(before) * 4096);
        }
        self.wal.set_pins(self.engine.journal_pins());
        // shortcut: counts the node's own regions; postings and overflow chains apart.
        let written = (self.engine.node_blocks(node).saturating_sub(before)) * 4096;
        self.flushed_bytes_since_checkpoint += written;
        Ok(written)
    }

    /// Save the engine's index state to the index zone:
    ///
    /// 1. Flush the trees to their dedicated 256 KiB BTREE-DESIGN§1 regions at
    ///    fixed slot offsets: the index trees ([`ChunkIndex`], [`TermIndex`],
    ///    [`ForwardIndex`], [`SequenceIndex`]) append one run of their changed
    ///    entries each; the others are rewritten whole.
    /// 2. Write the remaining indices as a length-prefixed CBOR blob at
    ///    [`LEGACY_CBOR_BLOB_OFFSET`] within the zone.
    pub fn save_index_state(&mut self) -> Result<(), EngineError> {
        if self.read_only {
            return Err(EngineError::ReadOnly);
        }

        let zone_offset = self.superblock.index_zone.offset;
        let zone_length = self.superblock.index_zone.length;

        // The forward-overflow area is the last of the zone's fixed areas.
        if zone_length < FIXED_AREAS_END {
            return Err(EngineError::NotImplemented(
                "index zone too small for the fixed-offset layout (needs ≥ 16 MiB for the postings and forward overflow areas)",
            ));
        }

        // 1. Flush every tree: an append to its region, or a move to a freshly allocated one
        //    whose `BlockRef` the next root takes (ENGINE-DESIGN§1.2).
        for node in IndexNode::ALL {
            self.write_node(node)?;
        }
        let dev = self.primary_device.as_ref();
        let shared: Arc<dyn BlockDevice> = Arc::clone(&self.primary_device) as _;
        let mut place = region_placer(
            &mut self.engine.bucket_alloc,
            &mut self.write_points,
            &mut self.placed,
            RegionGeometry::of(&self.superblock),
            self.wal.next_lsn(),
        );
        // Records change only with creation, content and state; tagging leaves them clean.
        if self.engine.object_table.is_dirty() {
            self.engine.object_table.flush_to_region(dev, &mut place)?;
        }
        self.engine.ontology.flush_to_region(dev, &mut place)?;
        self.engine.subscriptions.flush_to_region(&shared, &mut place)?;
        // TODO(ENGINE5): written only once backpointers change.
        if !self.engine.backpointer_table.is_empty() || !self.root.backpointer_root.is_null() {
            self.engine.backpointer_table.flush_to_region(dev, &mut place)?;
        }
        // Placement rules name tags by uid (QUERY-DESIGN§1.2).
        let ontology = &self.engine.ontology;
        self.pool.placement_rules_mut().flush_to_region(dev, &mut place, &|tag| ontology.uids.get(&tag).copied())?;
        drop(place);
        // The new regions count as live in the table this checkpoint writes; should the root
        // not commit, they only leak until mount recounts live sectors.
        // TODO(ALLOCATION10): live sectors recounted from the committed root.
        let mut allocator = RegionGeometry::of(&self.superblock).allocator(&mut self.engine.bucket_alloc);
        for placed in self.placed.values() {
            allocator.region_reached(&placed.block_ref, placed.size_log2)?;
        }
        // Bucket alloc + freespace LRU. Pool-scoped until ALLOCATION4 /
        // ALLOCATION5 split them per disk (ALLOCATION-DESIGN§1.2).
        self.engine
            .bucket_alloc
            .flush_to_region(self.primary_device.as_ref(), zone_offset + BUCKET_ALLOC_REGION_OFFSET)
            .map_err(EngineError::from)?;
        self.engine
            .freespace_lru
            .flush_to_region(
                self.primary_device.as_ref(),
                zone_offset + FREESPACE_LRU_REGION_OFFSET,
            )
            .map_err(EngineError::from)?;

        // 2. Build + write the legacy CBOR blob (everything else).
        let blob = build_index_blob(&self.engine, &self.blobs)?;
        let mut payload = Vec::new();
        into_writer(&blob, &mut payload)?;

        // Frame: [magic u32 le | length u32 le | cbor bytes ...]
        let total = 4 + 4 + payload.len() as u64;
        let blob_room = zone_length - LEGACY_CBOR_BLOB_OFFSET;
        if total > blob_room {
            return Err(EngineError::NotImplemented(
                "legacy index blob too large for the index zone — TODO(ENGINE8): \
                 migrate the remaining indices off the CBOR blob",
            ));
        }
        let mut framed = Vec::with_capacity(total as usize);
        framed.extend_from_slice(&INDEX_BLOB_MAGIC.to_le_bytes());
        framed.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        framed.extend_from_slice(&payload);
        self.primary_device
            .write_at(zone_offset + LEGACY_CBOR_BLOB_OFFSET, &framed)?;
        self.primary_device.sync()?;
        Ok(())
    }

    /// Reload the index state from disk (overwrites in-memory state).
    pub fn load_index_state(&mut self) -> Result<(), EngineError> {
        let zone_offset = self.superblock.index_zone.offset;
        let root = self.root;

        // Migrated indices and tables first.
        load_all_regions(
            &mut self.engine,
            &self.primary_device,
            primary_addressing(&self.superblock),
            zone_offset,
            &root,
        )?;

        // Legacy CBOR blob (oplog + unix_paths + scalars + transient
        // blob map). Object/location/ontology/subscriptions/backpointer
        // fields already loaded from their dedicated regions; the
        // legacy-blob applier no longer touches them.
        if let Some(blob) =
            read_index_blob(self.primary_device.as_ref(), &self.superblock)?
        {
            self.blobs = blob.blobs.clone();
            apply_index_blob(&mut self.engine, blob);
        }
        self.load_placement_rules()
    }

    /// Load the placement rules the active root names, resolving their
    /// queries' tag uids through the ontology; a root without the slot
    /// leaves the rule set empty.
    fn load_placement_rules(&mut self) -> Result<(), EngineError> {
        let root = self.root.placement_rules_root;
        if root.is_null() {
            return Ok(());
        }
        let offset = block_ref_offset(root, primary_addressing(&self.superblock))?;
        let ontology = &self.engine.ontology;
        *self.pool.placement_rules_mut() = PlacementRuleSet::load_from_region(
            self.primary_device.as_ref(),
            offset,
            &|uid| ontology.tags_by_uid.get(&uid).copied(),
        )?;
        Ok(())
    }

    /// Add a placement rule and commit it with a checkpoint
    /// (POOL-DESIGN§1.3, "Administrative changes commit by checkpoint");
    /// returns its rule id.
    pub fn add_placement_rule(&mut self, rule: mimisbrunnr_types::PlacementRule) -> Result<u64, EngineError> {
        if self.read_only {
            return Err(EngineError::ReadOnly);
        }
        let id = self.pool.add_placement_rule(rule);
        if let Err(error) = self.checkpoint() {
            self.pool.placement_rules_mut().remove(id);
            return Err(error);
        }
        Ok(id)
    }

    /// Remove a placement rule and commit with a checkpoint.
    pub fn remove_placement_rule(
        &mut self,
        id: u64,
    ) -> Result<Option<mimisbrunnr_types::PlacementRule>, EngineError> {
        if self.read_only {
            return Err(EngineError::ReadOnly);
        }
        let removed = self.pool.placement_rules_mut().remove(id);
        if removed.is_some() {
            self.checkpoint()?;
        }
        Ok(removed)
    }

    /// Replay every journal entry after the committed root's LSN (JOURNAL-DESIGN§1.5) and past
    /// `last_applied_lsn` against the engine.
    fn replay_wal(&mut self) -> Result<(), EngineError> {
        let root_lsn = self.root.lsn;
        let start = self.engine.last_applied_lsn.max(root_lsn).saturating_add(1);
        let entries = self.wal.entries_from(self.primary_device.as_ref(), start)?;
        for entry in entries {
            let kind = WalOpKind::from_u8(entry.op_kind)?;
            let lsn = entry.lsn;
            // Engine-only ops; checkpoint and others are handled separately.
            if matches!(kind, WalOpKind::Checkpoint) {
                continue;
            }
            // Skip ops the engine doesn't model — `replay_wal_op` handles
            // both engine-known and engine-unknown variants.
            if let Err(EngineError::LsnAlreadyApplied(_)) =
                replay_wal_op(&mut self.engine, kind, &entry.payload, lsn, entry.timestamp.physical_ns)
            {
                continue;
            }
            self.engine.note_journaled(lsn);
            self.wal.note_replayed(&entry);
            if let Ok(WalOp::AddTag(add)) = WalOp::decode(kind, &entry.payload) {
                self.move_out_if_encrypted(ObjectId::from_u64(add.oid))?;
            }
        }
        self.engine.settle_ontology()?;
        self.wal.set_pins(self.engine.journal_pins());
        Ok(())
    }

    /// Make every mutation before this call durable in the journal (JOURNAL-DESIGN§1.5),
    /// whatever durability it was made with; the trees are written only by a checkpoint.
    pub fn commit(&mut self) -> Result<(), EngineError> {
        if self.read_only {
            return Err(EngineError::ReadOnly);
        }
        self.journal_ontology(Durability::Sync)?;
        Ok(self.wal.flush(self.primary_device.as_ref())?)
    }

    /// Checkpoint (JOURNAL-DESIGN§1.5): mutations otherwise reach only the journal and the
    /// in-memory trees; [`Self::due`] says when one is due and [`Self::run_due`] runs it.
    ///
    /// 1. Make every journaled entry durable, then save index state to the index zone.
    /// 2. Append a `Checkpoint` WAL entry recording the new root: durable, it is the committed
    ///    root. The superblock is not written ([`Self::close`] writes it).
    /// 3. Name the checkpoint's jset as the journal's trim point.
    pub fn checkpoint(&mut self) -> Result<(), EngineError> {
        if self.read_only {
            return Err(EngineError::ReadOnly);
        }
        // Everything the trees are about to hold is durable in the journal first.
        self.commit()?;
        // 1. Save index state; the flushed trees' pins clear.
        self.save_index_state()?;
        self.flushed_bytes_since_checkpoint = 0;
        self.wal.set_pins(self.engine.journal_pins());

        // 2. Build a fresh root pointer carrying the LSN we're about to
        //    checkpoint at. Slots for trees that don't exist yet stay
        //    `BlockRef::ZERO` (see `create`).
        //
        // Note: `bucket_alloc_root` / `freespace_lru_root` are
        // **not** RootPointer fields — per ALLOCATION-DESIGN§1.2 / ALLOCATION-DESIGN§1.4 those
        // roots live on `DiskDescriptorOnDisk.{buckets_root,
        // freespace_root}`, not on the pool-wide root pointer. The
        // pool-scoped simplification keeps both regions in the
        // index zone instead, so the per-disk root fields stay
        // zeroed until ALLOCATION4 / ALLOCATION5 split the trees per disk.
        let next_lsn = self.wal.next_lsn();
        let mut new_root = self.root;
        new_root.seq = new_root.seq.saturating_add(1);
        new_root.lsn = next_lsn;
        // Trees that moved take their new regions; the regions they left are freed once the
        // root commits.
        let mut replaced = Vec::new();
        for (kind, placed) in &self.placed {
            if let Some(slot) = root_slot(&mut new_root, *kind) {
                if !slot.is_null() {
                    replaced.push(PlacedRegion { block_ref: *slot, size_log2: placed.size_log2 });
                }
                *slot = placed.block_ref;
            }
        }
        new_root.next_term_id = self.engine.terms.next_term_id();
        new_root.recompute_crc();

        // 3. Commit: the root is committed once the jset holding its `Checkpoint` entry is
        //    durable (JOURNAL-DESIGN§1.5); the superblock is not written.
        let checkpoint = WalOp::Checkpoint(Checkpoint {
            gc_reserve_buckets: 0,
            root_pointer: new_root,
        });
        let lsn = self.wal.append(
            self.primary_device.as_ref(),
            &checkpoint,
            self.engine.clock.now(),
        )?;

        // 4. Later jsets name this checkpoint's as the oldest replay needs.
        self.wal.checkpoint(lsn)?;
        new_root.lsn = lsn;
        new_root.recompute_crc();
        self.root = new_root;
        self.placed.clear();
        // The table on disk still counts them until the next checkpoint writes it: a leak on
        // crash, never a region freed early.
        let mut allocator = RegionGeometry::of(&self.superblock).allocator(&mut self.engine.bucket_alloc);
        for region in replaced {
            allocator.free_region(&self.write_points, &region.block_ref, region.size_log2)?;
        }

        // Track replay watermark.
        self.engine.last_applied_lsn = self.engine.last_applied_lsn.max(lsn);
        Ok(())
    }

    /// Clean unmount (JOURNAL-DESIGN§1.5): checkpoint, then write the committed root into
    /// every superblock copy as the hint the next mount starts from, with nothing after it to
    /// replay. A read-only engine just closes.
    pub fn close(mut self) -> Result<(), EngineError> {
        if self.read_only {
            return Ok(());
        }
        self.checkpoint()?;
        let root = self.root;
        self.superblock.commit_root(self.primary_device.as_ref(), root)?;
        Ok(())
    }

    /// The committed root: the newest durable checkpoint's (JOURNAL-DESIGN§1.5).
    pub fn committed_root(&self) -> &mimisbrunnr_storage::RootPointer {
        &self.root
    }

    // -------------------------------------------------------------------
    // Disk lifecycle proxies.
    // -------------------------------------------------------------------

    pub fn add_disk(&mut self, entry: DiskConfigEntry) -> Result<DiskId, EngineError> {
        if self.read_only {
            return Err(EngineError::ReadOnly);
        }
        let id = self.pool.add_disk(entry)?;
        // The pool wrote its state around the cache.
        self.primary_device.clear();
        // Keep the in-engine `config` mirror in sync, then let the pool
        // manager persist its authoritative copy.
        self.config = self.pool.config().clone();
        self.pool.save_config(&self.config_path)?;
        Ok(id)
    }

    pub fn remove_disk(&mut self, id: DiskId) -> Result<(), EngineError> {
        if self.read_only {
            return Err(EngineError::ReadOnly);
        }
        self.pool.remove_disk(id)?;
        // The pool wrote its state around the cache.
        self.primary_device.clear();
        self.config = self.pool.config().clone();
        self.pool.save_config(&self.config_path)?;
        Ok(())
    }

    pub fn status(&self) -> Result<EngineStatus, EngineError> {
        Ok(EngineStatus {
            pool: self.pool.status(),
            object_count: self.engine.object_count(),
            tag_count: self.engine.terms.tag_count()?,
            term_count: self.engine.terms.term_count()?,
            chunk_count: self.engine.chunk_index.chunk_count(),
            forward_objects: self.engine.forward_index.object_count()?,
            oplog_len: self.engine.oplog.len(),
            wal_next_lsn: self.wal.next_lsn(),
            last_checkpoint_lsn: self.wal.last_checkpoint_lsn(),
        })
    }

    // -------------------------------------------------------------------
    // Public mutation surface — wraps `Engine::*`, projects to a WAL op and
    // appends it with the call's durability (JOURNAL-DESIGN§1.5).
    // -------------------------------------------------------------------

    pub fn create_object(&mut self, durability: Durability) -> Result<ObjectId, EngineError> {
        if self.read_only {
            return Err(EngineError::ReadOnly);
        }
        let oid = self.engine.create_object()?;
        self.append_wal(&OpKind::CreateObject { oid }, durability)?;
        Ok(oid)
    }

    pub fn delete_object(&mut self, oid: ObjectId, durability: Durability) -> Result<(), EngineError> {
        if self.read_only {
            return Err(EngineError::ReadOnly);
        }
        for deleted in self.engine.delete_with_parts(oid)? {
            self.append_wal(&OpKind::DeleteObject { oid: deleted }, durability)?;
        }
        Ok(())
    }

    pub fn add_tag(&mut self, oid: ObjectId, tag: TagId, durability: Durability) -> Result<(), EngineError> {
        if self.read_only {
            return Err(EngineError::ReadOnly);
        }
        self.engine.add_tag(oid, tag)?;
        self.move_out_if_encrypted(oid)?;
        self.append_wal(&OpKind::AddTag { oid, tag }, durability)?;
        Ok(())
    }

    pub fn remove_tag(&mut self, oid: ObjectId, tag: TagId, durability: Durability) -> Result<(), EngineError> {
        if self.read_only {
            return Err(EngineError::ReadOnly);
        }
        self.engine.remove_tag(oid, tag)?;
        self.append_wal(&OpKind::RemoveTag { oid, tag }, durability)?;
        Ok(())
    }

    pub fn set_attr(
        &mut self,
        oid: ObjectId,
        key: TagId,
        value: Value,
        durability: Durability,
    ) -> Result<(), EngineError> {
        if self.read_only {
            return Err(EngineError::ReadOnly);
        }
        self.engine.set_attr(oid, key, value.clone())?;
        self.append_wal(&OpKind::SetAttr { oid, key, value }, durability)?;
        Ok(())
    }

    /// Remove the attribute `(key, value)`; journaled by its term
    /// (JOURNAL-DESIGN§1.3). A value never interned is no attribute of anything.
    pub fn remove_attr(
        &mut self,
        oid: ObjectId,
        key: TagId,
        value: &Value,
        durability: Durability,
    ) -> Result<(), EngineError> {
        if self.read_only {
            return Err(EngineError::ReadOnly);
        }
        let Some(term_id) = self.engine.terms.term_id_of(key, value)? else {
            return Ok(());
        };
        self.engine.remove_attr(oid, term_id)?;
        self.append_wal(&OpKind::RemoveAttr { oid, term_id }, durability)?;
        Ok(())
    }

    pub fn add_relation(
        &mut self,
        oid: ObjectId,
        predicate: TagId,
        target: ObjectId,
        durability: Durability,
    ) -> Result<(), EngineError> {
        if self.read_only {
            return Err(EngineError::ReadOnly);
        }
        self.engine.add_relation(oid, predicate, target)?;
        self.append_wal(&OpKind::AddRelation { oid, predicate, target }, durability)?;
        Ok(())
    }

    pub fn remove_relation(
        &mut self,
        oid: ObjectId,
        predicate: TagId,
        target: ObjectId,
        durability: Durability,
    ) -> Result<(), EngineError> {
        if self.read_only {
            return Err(EngineError::ReadOnly);
        }
        self.engine.remove_relation(oid, predicate, target)?;
        self.append_wal(&OpKind::RemoveRelation { oid, predicate, target }, durability)?;
        Ok(())
    }

    /// Place `oid` at `order` in collection `term_id` it carries directly:
    /// a position for an ordered collection, an encoded score
    /// (`mimisbrunnr_index::encode_score`) for a ranked one.
    pub fn set_order(&mut self, oid: ObjectId, term_id: u64, order: u64, durability: Durability) -> Result<(), EngineError> {
        if self.read_only {
            return Err(EngineError::ReadOnly);
        }
        self.engine.set_order(oid, term_id, order)?;
        self.append_wal(&OpKind::SetOrder { oid, term_id, order }, durability)?;
        Ok(())
    }

    /// Respace ordered collection `term_id` at 2²⁰ intervals.
    pub fn renumber_sequence(&mut self, term_id: u64, durability: Durability) -> Result<(), EngineError> {
        if self.read_only {
            return Err(EngineError::ReadOnly);
        }
        self.engine.renumber_sequence(term_id)?;
        self.append_wal(&OpKind::RenumberSequence { term_id }, durability)?;
        Ok(())
    }

    /// Place `oid` after the last member of ordered collection `term_id`.
    pub fn append_to_collection(&mut self, oid: ObjectId, term_id: u64, durability: Durability) -> Result<(), EngineError> {
        let order = match self.engine.append_order(term_id)? {
            Some(order) => order,
            None => {
                self.renumber_sequence(term_id, durability)?;
                self.engine.append_order(term_id)?.ok_or(EngineError::NotImplemented("collection longer than 2⁴⁴ members"))?
            }
        };
        self.set_order(oid, term_id, order, durability)
    }

    /// Place `oid` between members `after` and `before` (either absent at an
    /// end) of ordered collection `term_id`, renumbering first when they touch.
    pub fn insert_into_collection(
        &mut self,
        oid: ObjectId,
        term_id: u64,
        after: Option<ObjectId>,
        before: Option<ObjectId>,
        durability: Durability,
    ) -> Result<(), EngineError> {
        let order = match self.engine.order_between(term_id, after, before)? {
            Some(order) => order,
            None => {
                self.renumber_sequence(term_id, durability)?;
                self.engine
                    .order_between(term_id, after, before)?
                    .ok_or(EngineError::NotInCollection { oid: after.or(before).unwrap_or(oid), term_id })?
            }
        };
        self.set_order(oid, term_id, order, durability)
    }

    /// Write the open journal set if a `Buffered` entry's deadline is at or
    /// before `now_ns` (physical time from the caller's clock); never blocks
    /// on anything else. Returns whether it wrote.
    pub fn flush_due(&mut self, now_ns: i64) -> Result<bool, EngineError> {
        if self.read_only {
            return Ok(false);
        }
        Ok(self.wal.flush_due(self.primary_device.as_ref(), now_ns)?)
    }

    /// Run the transform pipeline, persist the bytes into the in-memory
    /// `blobs` map (placeholder) and append a `WriteBlob` WAL op.
    /// TODO(BLOB1): write to the blob zone via the placement engine
    /// rather than an in-RAM HashMap.
    pub fn write_blob(
        &mut self,
        oid: ObjectId,
        plaintext: &[u8],
        durability: Durability,
    ) -> Result<BlobWriteResult, EngineError> {
        if self.read_only {
            return Err(EngineError::ReadOnly);
        }
        // At most 40 bytes live in the record, unless the object's policy encrypts it
        // (METADATA-DESIGN§1.2 `Inline`).
        if plaintext.len() <= mimisbrunnr_meta::LOCATOR_SIZE && !self.engine.policy_encrypts(oid)? {
            let content_hash = self.engine.write_inline(oid, plaintext)?;
            self.blobs.remove(&oid.local_seq());
            self.append_wal(&OpKind::WriteInline { oid, content_hash, data: plaintext.to_vec() }, durability)?;
            let size = plaintext.len() as u64;
            return Ok(BlobWriteResult { content_hash, original_size: size, stored_size: size, data: plaintext.to_vec() });
        }
        let res = self.engine.write_blob(oid, plaintext)?;
        self.blobs.insert(oid.local_seq(), res.data.clone());
        self.append_wal(
            &OpKind::WriteBlob {
                oid,
                content_hash: res.content_hash,
                size: res.original_size,
            },
            durability,
        )?;
        Ok(res)
    }

    /// Read previously-written blob bytes for `oid`. Returns
    /// `Ok(Some(bytes))` if a blob is present, `Ok(None)` if `oid` has
    /// never been written. The bytes returned are the **post-transform**
    /// payload (whatever `write_blob` stored).
    ///
    /// `Inline` content is read from the record.
    /// TODO(BLOB2): read what the record's locator names and run the inverse
    /// transform pipeline.
    pub fn read_blob(&self, oid: ObjectId) -> Result<Option<Vec<u8>>, EngineError> {
        if let Some(content) = self.engine.object_table.get(oid.to_u64()).and_then(|record| record.inline_content()) {
            return Ok(Some(content.to_vec()));
        }
        Ok(self.blobs.get(&oid.local_seq()).cloned())
    }

    /// An `Inline` object whose policy has come to encrypt it moves its content out of
    /// the record, in the same commit as the tag that brought the policy (METADATA-DESIGN§1.2).
    fn move_out_if_encrypted(&mut self, oid: ObjectId) -> Result<(), EngineError> {
        if let Some(content) = self.engine.move_out_if_encrypted(oid)? {
            self.blobs.insert(oid.local_seq(), content);
        }
        Ok(())
    }

    /// Subscribe through the in-memory engine; no WAL entry. Subscriptions
    /// are persisted opaquely as part of the index-zone CBOR blob.
    pub fn subscribe(
        &mut self,
        name: String,
        query: Query,
        interest: ChangeInterest,
        retention: Retention,
    ) -> Result<SubscriptionId, EngineError> {
        if self.read_only {
            return Err(EngineError::ReadOnly);
        }
        self.engine.subscribe(name, query, interest, retention)
    }

    /// Install an ontology module: its records are journaled together, in one
    /// jset, as `OntologyPut` entries with `durability`. On failure nothing changes.
    pub fn install_ontology_module(
        &mut self,
        module: OntologyModule,
        durability: Durability,
    ) -> Result<InstallResult, EngineError> {
        self.change_ontology(durability, |engine| engine.install_ontology_module(module))
    }

    /// Install a compiled module for `installer`, journaled as
    /// [`Self::install_ontology_module`] journals it.
    pub fn install_compiled_module(
        &mut self,
        compiled: CompiledModule,
        installer: &str,
        durability: Durability,
    ) -> Result<InstallResult, EngineError> {
        self.change_ontology(durability, |engine| engine.install_compiled_module(compiled, installer))
    }

    /// Upgrade an installed ontology module, its changed records journaled together with
    /// `durability`. On failure nothing changes.
    pub fn upgrade_ontology_module(
        &mut self,
        module: OntologyModule,
        durability: Durability,
    ) -> Result<InstallResult, EngineError> {
        self.change_ontology(durability, |engine| engine.upgrade_ontology_module(module))
    }

    /// Remove an installed ontology module under scrub policy `policy`: its changed records
    /// journaled together, then one removal per object the dropped tags leave; what its
    /// rules alone derived is withdrawn. Returns the dropped tags.
    pub fn remove_ontology_module(
        &mut self,
        module_id: &str,
        policy: ScrubPolicy,
        durability: Durability,
    ) -> Result<Vec<TagId>, EngineError> {
        let (dropped, ops) = self.change_ontology(durability, |engine| engine.remove_ontology_module(module_id, policy))?;
        self.journal_ops(&ops, durability)?;
        Ok(dropped)
    }

    /// Remove every orphan tag from every object and the ontology, journaled as
    /// [`Self::remove_ontology_module`] journals. Returns the dropped tags.
    pub fn scrub_orphans(&mut self, durability: Durability) -> Result<Vec<TagId>, EngineError> {
        let (dropped, ops) = self.change_ontology(durability, Engine::scrub_orphans)?;
        self.journal_ops(&ops, durability)?;
        Ok(dropped)
    }

    /// Adopt orphan `tag` into installed module `module_id`, the changed records journaled.
    pub fn adopt_orphan(&mut self, tag: TagId, module_id: &str, durability: Durability) -> Result<(), EngineError> {
        self.change_ontology(durability, |engine| Ok(engine.ontology.adopt(tag, &module_id.to_owned())?))
    }

    /// Upgrade an installed module to `compiled`, forcing its blocked changes when `force`
    /// ([`Engine::upgrade_compiled_module`]): the changed records journaled together, then
    /// one entry per change made on an object.
    pub fn upgrade_compiled_module(&mut self, compiled: CompiledModule, force: bool, durability: Durability) -> Result<InstallResult, EngineError> {
        let (result, ops) = self.change_ontology(durability, |engine| engine.upgrade_compiled_module(compiled, force))?;
        self.journal_ops(&ops, durability)?;
        Ok(result)
    }

    /// Move every object carrying `source` to `target` ([`Engine::migrate`]), journaled.
    pub fn migrate(&mut self, source: TagId, target: TagId, durability: Durability) -> Result<usize, EngineError> {
        if self.read_only {
            return Err(EngineError::ReadOnly);
        }
        let ops = self.engine.migrate(source, target)?;
        self.journal_ops(&ops, durability)?;
        Ok(ops.len())
    }

    fn journal_ops(&mut self, ops: &[OpKind], durability: Durability) -> Result<(), EngineError> {
        for op in ops {
            self.append_wal(op, durability)?;
        }
        Ok(())
    }

    /// Apply `change` to the ontology and journal its records in one jset; on failure
    /// restore the ontology as it was.
    fn change_ontology<T>(
        &mut self,
        durability: Durability,
        change: impl FnOnce(&mut Engine) -> Result<T, EngineError>,
    ) -> Result<T, EngineError> {
        if self.read_only {
            return Err(EngineError::ReadOnly);
        }
        // Earlier changes (ad-hoc tags) go first.
        self.journal_ontology(durability)?;
        let before = self.engine.ontology.clone();
        let result = change(&mut self.engine).and_then(|result| self.journal_ontology(durability).map(|()| result));
        if let Err(error) = result {
            self.engine.ontology = before;
            self.engine.subscriptions.refresh_ontology_links(&self.engine.ontology);
            // The change's own error is the one to report; a failure restoring after it too.
            return Err(match self.engine.refresh_closures() {
                Ok(()) => error,
                Err(restoring) => EngineError::Restore { cause: Box::new(error), restoring: Box::new(restoring) },
            });
        }
        result
    }

    // -------------------------------------------------------------------
    // Snapshot + reconcile stubs.
    // -------------------------------------------------------------------

    /// Snapshot creation — SPECIFICATION-DESIGN§11 / SNAPSHOTS-DESIGN§1. Stub until SNAPSHOT6.
    pub fn snapshot_create(
        &mut self,
        _label: Option<String>,
    ) -> Result<u32, EngineError> {
        Err(EngineError::NotImplemented(
            "snapshots — SNAPSHOTS-DESIGN§1 (snapshot tree, ancestor bitmap, sidecar history btrees)",
        ))
    }

    /// Reconcile work-queue driver — SPECIFICATION-DESIGN§17 / RECONCILE-DESIGN§1. Stub.
    pub fn reconcile_step(&mut self, _max_items: usize) -> Result<usize, EngineError> {
        // TODO(RECONCILE2): drive the reconcile work-queue.
        Ok(0)
    }

    // -------------------------------------------------------------------
    // Internals.
    // -------------------------------------------------------------------

    /// Journal the ontology records changed since the last call, all in one
    /// jset, so they replay before any later entry that names their tags.
    fn journal_ontology(&mut self, durability: Durability) -> Result<(), EngineError> {
        let ops: Vec<WalOp> = self
            .engine
            .ontology
            .take_record_changes()?
            .into_iter()
            .map(|((record_kind, a, b), record)| match record {
                Some(record) => WalOp::OntologyPut(OntologyPut { record_kind, a, b, record }),
                None => WalOp::OntologyDelete(OntologyDelete { record_kind, a, b }),
            })
            .collect();
        // An empty `Sync` batch would flush the open jset early; the op after it does that.
        if !ops.is_empty() {
            self.wal.append_batch(self.primary_device.as_ref(), &ops, self.engine.clock.now(), durability)?;
        }
        Ok(())
    }

    fn append_wal(&mut self, op: &OpKind, durability: Durability) -> Result<u64, EngineError> {
        // The mutation's own time, which replay gives the change back.
        let mutated_at = self.engine.clock.latest();
        self.journal_ontology(durability)?;
        let wal_op = project_op(op);
        let lsns = self.wal.append_batch(self.primary_device.as_ref(), &[wal_op], mutated_at, durability)?;
        self.engine.note_journaled(lsns[0]);
        self.wal.set_pins(self.engine.journal_pins());
        self.relieve_journal_pressure()?;
        Ok(lsns[0])
    }
}

// ----------------------------------------------------------------------
// Index-zone CBOR helpers (free functions to avoid borrow conflicts).
// ----------------------------------------------------------------------

/// Load every index / table from its dedicated 256 KiB
/// BTREE-DESIGN§1 B+ tree region. Used by [`DiskEngine::open`],
/// [`DiskEngine::open_read_only`] and [`DiskEngine::load_index_state`].
///
/// Indices and tables are read from the offsets named by the
/// active `RootPointer.*_root` slots. A `BlockRef::ZERO` slot
/// indicates a tree that was never initialised → return
/// `default()` (empty). Pools created before the slots were populated
/// therefore start blank; recreate the pool to load existing data.
///
/// The bootstrap roots (`bucket_alloc`, `freespace_lru`) stay at fixed
/// offsets in the index zone; per ALLOCATION-DESIGN§1.2 they're meant to live on
/// per-disk roots (`DiskDescriptorOnDisk.{buckets_root, freespace_root}`)
/// — the per-disk split is ALLOCATION4 / ALLOCATION5.
fn load_all_regions(
    engine: &mut Engine,
    device: &Arc<PrimaryDevice>,
    addressing: DiskAddressing,
    zone_offset: u64,
    root: &mimisbrunnr_storage::RootPointer,
) -> Result<(), EngineError> {
    let root = *root;
    let offset = |block_ref: BlockRef| block_ref_offset(block_ref, addressing);
    let shared: Arc<dyn BlockDevice> = Arc::clone(device) as _;
    engine.chunk_index = if root.chunk_index_root.is_null() {
        ChunkIndex::default()
    } else {
        ChunkIndex::load_from_region(&shared, offset(root.chunk_index_root)?)?
    };
    engine.terms = if root.term_dictionary_root.is_null() || root.term_table_root.is_null() {
        TermIndex::default()
    } else {
        TermIndex::load_from_regions(
            &shared,
            offset(root.term_dictionary_root)?,
            offset(root.term_table_root)?,
            postings_area(addressing, zone_offset, &root)?,
            root.next_term_id,
        )?
    };
    engine.forward_index = if root.forward_index_root.is_null() {
        ForwardIndex::default()
    } else {
        ForwardIndex::load_from_region(&shared, addressing, offset(root.forward_index_root)?)?
    };
    engine.sequences = if root.sequences_root.is_null() {
        SequenceIndex::default()
    } else {
        SequenceIndex::load_from_region(&shared, offset(root.sequences_root)?)?
    };
    engine.object_table = if root.object_table_root.is_null() {
        ObjectTable::default()
    } else {
        ObjectTable::load_from_region(device, offset(root.object_table_root)?)?
    };
    engine.ontology = if root.ontology_root.is_null() {
        OntologyState::default()
    } else {
        OntologyState::load_from_region(device, offset(root.ontology_root)?)?
    };
    engine.refresh_closures()?;
    engine.subscriptions = if root.subscriptions_root.is_null() {
        SubscriptionEngine::default()
    } else {
        SubscriptionEngine::load_from_region(&shared, offset(root.subscriptions_root)?)?
    };
    engine.backpointer_table = if root.backpointer_root.is_null() {
        BackpointerTable::default()
    } else {
        BackpointerTable::load_from_region(device, offset(root.backpointer_root)?)?
    };
    // Bootstrap roots stay at fixed offsets (ALLOCATION4 / ALLOCATION5 split them per disk).
    engine.bucket_alloc =
        BucketAllocTable::load_from_region(device, zone_offset + BUCKET_ALLOC_REGION_OFFSET)
            .map_err(EngineError::from)?;
    engine.freespace_lru =
        FreespaceLru::load_from_region(device, zone_offset + FREESPACE_LRU_REGION_OFFSET)
            .map_err(EngineError::from)?;
    Ok(())
}

fn build_index_blob(
    engine: &Engine,
    blobs: &HashMap<u64, Vec<u8>>,
) -> Result<IndexBlob, EngineError> {
    // object_table, ontology, subscriptions, and
    // every index live in dedicated 256 KiB BTREE-DESIGN§1 B+
    // tree regions; they are not carried in the legacy blob.
    Ok(IndexBlob {
        unix_paths_bytes: engine.unix_paths.serialise()?,
        oplog_bytes: engine.oplog.serialise()?,
        next_oid_local: engine.next_oid_local(),
        next_tag_id: engine.ontology.next_tag_id,
        last_applied_lsn: engine.last_applied_lsn,
        blobs: blobs.clone(),
    })
}

fn read_index_blob(
    device: &dyn BlockDevice,
    superblock: &Superblock,
) -> Result<Option<IndexBlob>, EngineError> {
    let zone_offset = superblock.index_zone.offset;
    let zone_length = superblock.index_zone.length;
    if zone_length < LEGACY_CBOR_BLOB_OFFSET + 8 {
        return Ok(None);
    }
    let blob_offset = zone_offset + LEGACY_CBOR_BLOB_OFFSET;
    let blob_room = zone_length - LEGACY_CBOR_BLOB_OFFSET;
    let mut header = [0u8; 8];
    device.read_at(blob_offset, &mut header)?;
    let magic = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
    if magic == 0 {
        // Fresh zone — no payload yet.
        return Ok(None);
    }
    if magic != INDEX_BLOB_MAGIC {
        // Treat as corruption — skip rather than fail boot. The WAL
        // replay will rebuild what it can.
        // TODO(ENGINE8): surface this to the operator instead.
        return Ok(None);
    }
    let payload_len = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as u64;
    if payload_len + 8 > blob_room {
        return Ok(None);
    }
    let mut payload = vec![0u8; payload_len as usize];
    device.read_at(blob_offset + 8, &mut payload)?;
    let blob: IndexBlob = from_reader(payload.as_slice())?;
    Ok(Some(blob))
}

fn apply_index_blob(engine: &mut Engine, blob: IndexBlob) {
    // Forward / tag / range / chunk / kv indices, plus
    // object_table / ontology / subscriptions, all live
    // in dedicated B+ tree regions; the engine fields are populated by
    // the per-region loaders in `load_index_state` before this function
    // runs. The legacy blob carries only unix_paths, oplog, and a
    // few scalars.
    if let Ok(p) = PathProjection::deserialise(&blob.unix_paths_bytes) {
        engine.unix_paths = p;
    }
    if let Ok(ol) = OpLog::deserialise(&blob.oplog_bytes) {
        engine.oplog = ol;
    }
    // Counters.
    {
        let mut next_local = blob.next_oid_local;
        // Defensive: can't be smaller than the engine's own counter.
        if engine.next_oid_local() > next_local {
            next_local = engine.next_oid_local();
        }
        // Use the public `ensure_oid_exists` API to nudge the counter.
        if next_local > engine.next_oid_local() {
            // Materialise a "ghost" oid one less than next_local; this
            // advances `next_oid_local` to exactly `next_local`.
            let ghost_local = next_local.saturating_sub(1);
            let ghost = ObjectId::from_parts(engine.node_id, ghost_local);
            let _ = engine.ensure_oid_exists(ghost);
        }
    }
    engine.last_applied_lsn = engine.last_applied_lsn.max(blob.last_applied_lsn);
    // TODO(ENGINE7): the `Tag` counter of the root list head. The ontology
    // load set a floor above every live tag; the blob restores a higher
    // counter when the newest tags were removed.
    engine.ontology.next_tag_id = engine.ontology.next_tag_id.max(blob.next_tag_id);
}

