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
//! The named trees (chunk index, term dictionary, table and postings, forward index, sequences,
//! object table, ontology, subscriptions, backpointers, placement rules) live in 256 KiB
//! BTREE-DESIGN§1 regions allocated from the buckets after the index zone's fixed areas
//! and named by the root's slots (ENGINE-DESIGN§1.2). The fixed areas hold what is not
//! yet allocated, with the remaining state (oplog, path contexts, scalar bookkeeping)
//! in a length-prefixed CBOR blob:
//!
//! ```text
//! [zone.offset + 2816 KiB]           FreespaceLru region      (256 KiB)
//! [zone.offset + 3072 KiB]           Legacy CBOR blob         (MIXI magic + u32 len + CBOR)
//! [zone.offset + 8 MiB]              Forward overflow area    (32 × 256 KiB)
//! [zone.offset + 16 MiB]             end of the fixed areas
//! ```
//!
//! These fixed offsets give way to allocator placement in ENGINE4.
//!
//! Each disk's bucket alloc table is a tree its disk descriptor's `buckets_root` names
//! (ALLOCATION-DESIGN§1.2), not the root list; a checkpoint writes a changed one whole into
//! new regions after allocating every other region it writes. The freespace LRU is still
//! one pool-scoped region in the index zone. TODO(ALLOCATION5): rooted in
//! `DiskDescriptor.freespace_root`.
//!
//! The legacy blob now carries only:
//!
//! - `oplog` (not yet migrated; ENGINE6),
//! - `unix_paths` (the in-memory Unix view, `mimisbrunnr-unix::PathProjection`;
//!   replaced by the hierarchical `unix-path` key in UNIX1),
//! - scalar bookkeeping (`next_oid_local`, `next_tag_id`),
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

use std::{collections::HashMap, sync::Arc};

use ciborium::{de::from_reader, ser::into_writer};
use log::{trace, warn};
use mimisbrunnr_index::{ChunkIndex, ForwardIndex, SequenceIndex, TermIndex};
use mimisbrunnr_meta::{BackpointerTable, ObjectTable};

/// Fixed areas within the index zone; the named trees' regions are allocated from the blob
/// zone's buckets instead ([`region_placer`]). TODO(ENGINE4): these go with the zones.
pub(crate) const FREESPACE_LRU_REGION_OFFSET: u64 = 2816 * 1024;
/// See [`FREESPACE_LRU_REGION_OFFSET`].
pub(crate) const LEGACY_CBOR_BLOB_OFFSET: u64 = 3072 * 1024;
/// The legacy CBOR blob's room: the forward-overflow area follows it.
const LEGACY_CBOR_BLOB_ROOM: u64 = FORWARD_OVERFLOW_AREA_OFFSET - LEGACY_CBOR_BLOB_OFFSET;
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

/// Where trees' regions are allocated on the primary disk: the buckets after the index area's
/// fixed areas (the journal and those areas precede them), short of the last bucket, which
/// holds a superblock copy.
// TODO(ENGINE4): every bucket past the first usable one, once the fixed areas retire.
#[derive(Clone, Copy)]
struct RegionGeometry {
    addressing: DiskAddressing,
    first_bucket: u32,
    end_bucket: u32,
}

impl RegionGeometry {
    fn of(superblock: &Superblock) -> Self {
        let bucket_size = 1u64 << superblock.bucket_size_log2;
        let fixed_areas_end = INDEX_AREA_OFFSET + FIXED_AREAS_END;
        let last_bucket = superblock.device_capacity.saturating_sub(BLOCK_SIZE as u64) / bucket_size;
        Self {
            addressing: primary_addressing(superblock),
            first_bucket: u32::try_from(fixed_areas_end.div_ceil(bucket_size)).unwrap_or(u32::MAX),
            end_bucket: u32::try_from(last_bucket).unwrap_or(u32::MAX),
        }
    }

    /// The allocator over the primary disk's table among `tables`, created empty on first use.
    fn allocator<'a>(&self, tables: &'a mut BTreeMap<DiskId, BucketAllocTable>) -> BucketAllocator<'a> {
        let addressing = self.addressing;
        let table = tables.entry(addressing.disk_id).or_default();
        BucketAllocator::new(table, addressing.disk_id, addressing.bucket_size_log2, self.first_bucket, self.end_bucket)
    }
}

/// A placer allocating each fresh region from the primary disk's table among `tables` through
/// `write_points`, at `created_lsn` (ENGINE-DESIGN§1.2).
fn node_placer<'a>(
    tables: &'a mut BTreeMap<DiskId, BucketAllocTable>,
    write_points: &'a mut WritePoints,
    geometry: RegionGeometry,
    created_lsn: u64,
) -> impl FnMut(&RegionParams) -> Result<PlacedNode, StorageError> + 'a {
    move |params: &RegionParams| {
        let block_ref = geometry.allocator(tables).alloc_region(write_points, BucketKind::Node, params.region_size_log2)?;
        Ok(PlacedNode { offset: geometry.addressing.block_offset(&block_ref)?, created_lsn, block_ref })
    }
}

/// A [`node_placer`] for trees kept as one region, recording each in `placed` by its tree's
/// kind.
fn region_placer<'a>(
    tables: &'a mut BTreeMap<DiskId, BucketAllocTable>,
    write_points: &'a mut WritePoints,
    placed: &'a mut BTreeMap<u16, PlacedRegion>,
    geometry: RegionGeometry,
    created_lsn: u64,
) -> impl FnMut(&RegionParams) -> Result<PlacedNode, StorageError> + 'a {
    let mut place = node_placer(tables, write_points, geometry, created_lsn);
    move |params: &RegionParams| {
        let node = place(params)?;
        // A region placed and replaced before any root reached it is closed, never live.
        placed.insert(params.kind as u16, PlacedRegion { block_ref: node.block_ref, size_log2: params.region_size_log2 });
        Ok(node)
    }
}

/// Every region the journaled trees take as last written or loaded, with its `region_size_log2`.
fn journaled_tree_regions(engine: &Engine) -> HashMap<BlockRef, u8> {
    engine
        .journaled_trees()
        .iter()
        .flat_map(|(_, tree)| &tree.nodes)
        .flat_map(|(pointer, size_log2)| pointer.copies().iter().map(|copy| (*copy, *size_log2)))
        .collect()
}

/// The regions of each table's tree as last written or loaded.
fn table_tree_regions(tables: &BTreeMap<DiskId, BucketAllocTable>) -> BTreeMap<DiskId, Vec<BlockRef>> {
    tables.iter().map(|(disk_id, table)| (*disk_id, table.tree_regions().to_vec())).collect()
}

/// Allocate regions for the bucket alloc tables of `regions`' disks until each holds as many as
/// its table's tree takes (BTREE-DESIGN§1.2). Every region comes from the primary disk and
/// changes its table, which may then take one more, so the counts are taken again until none
/// grows.
fn allocate_table_regions(
    tables: &mut BTreeMap<DiskId, BucketAllocTable>,
    write_points: &mut WritePoints,
    geometry: RegionGeometry,
    regions: &mut BTreeMap<DiskId, Vec<BlockRef>>,
) -> Result<(), EngineError> {
    loop {
        let mut grew = false;
        for (disk_id, allocated) in regions.iter_mut() {
            loop {
                let table = tables.get(disk_id).ok_or(mimisbrunnr_pool::PoolError::DiskNotFound(*disk_id))?;
                if allocated.len() >= table.tree_node_count()? {
                    break;
                }
                allocated.push(geometry.allocator(tables).alloc_region(write_points, BucketKind::Node, BUCKET_ALLOC_REGION_SIZE_LOG2)?);
                grew = true;
            }
        }
        if !grew {
            return Ok(());
        }
    }
}

/// A region allocated for a tree since the last checkpoint.
#[derive(Clone, Copy)]
struct PlacedRegion {
    block_ref: BlockRef,
    size_log2: u8,
}

/// Byte offset on the primary disk of the node a root slot or a parent names, after the dereference check
/// against the resident generations of its disk's alloc table in `tables` (ALLOCATION-DESIGN§1.3).
/// A slot naming another disk fails with [`StorageError::CrossDiskBlockRef`], one with another
/// generation than its bucket's, or on a disk without a table, with
/// [`StorageError::StaleBlockRef`]: the committed root is corrupt.
///
fn block_ref_offset(
    block_ref: BlockRef,
    addressing: DiskAddressing,
    tables: &BTreeMap<DiskId, BucketAllocTable>,
) -> Result<u64, StorageError> {
    let offset = addressing.block_offset(&block_ref)?;
    match tables.get(&block_ref.disk_id) {
        Some(table) => table.check(&block_ref)?,
        None => return Err(StorageError::StaleBlockRef { expected: block_ref.generation, actual: 0 }),
    }
    Ok(offset)
}

/// Copies of every tree node. TODO(ENGINE15): R from the pool's disks.
const METADATA_REPLICAS: u8 = 1;

/// The primary disk's journal at mount (ENGINE-DESIGN§1.2): opened at the jset the superblock's
/// checkpoint hint names when that jset is still there — the only one read after a clean
/// unmount — else recovered whole; with the entries from there on and the valid jsets read
/// from the hint (`None` for a whole recovery).
fn mount_journal(
    device: &dyn BlockDevice,
    superblock: &Superblock,
    read_only: bool,
) -> Result<(Wal, Vec<WalEntry>, Option<usize>), EngineError> {
    let hint = superblock.checkpoint_hint;
    let (log2, buckets) = (superblock.bucket_size_log2, superblock.journal_buckets());
    if hint.lsn != 0
        && let Some(hinted) = Wal::open_at(device, log2, buckets, (hint.journal_index, hint.sector, hint.lsn), read_only)?
    {
        return Ok((hinted.wal, hinted.entries, Some(hinted.jsets_read)));
    }
    let wal = if read_only { Wal::open_read_only(device, log2, buckets)? } else { Wal::open(device, log2, buckets)? };
    let entries = wal.entries_from(device, 0)?;
    Ok((wal, entries, None))
}

/// The committed root (JOURNAL-DESIGN§1.5): the newest `Checkpoint` entry among `entries`, its
/// `lsn` that entry's; an empty list when there is none.
fn find_committed_root(entries: &[WalEntry]) -> Result<RootList, EngineError> {
    let mut root = RootList::new(METADATA_REPLICAS)?;
    for entry in entries.iter().filter(|entry| entry.op_kind == WalOpKind::Checkpoint as u8) {
        if let WalOp::Checkpoint(checkpoint) = WalOp::decode(WalOpKind::Checkpoint, &entry.payload)? {
            root = checkpoint.roots;
            root.lsn = entry.lsn;
        }
    }
    Ok(root)
}
use mimisbrunnr_cache::BlockCache;
use mimisbrunnr_ontology::{CompiledModule, InstallResult, OntologyModule, OntologyState, ScrubPolicy};
use mimisbrunnr_pool::{
    AdministrativeState, DeviceSpec, DiskDescriptorSet, DiskSetup, INDEX_AREA_LENGTH, INDEX_AREA_OFFSET, PlacementRuleSet, PoolManager,
    PoolSetup, PoolState, PoolStatus,
};
use mimisbrunnr_storage::{
    BLOCK_SIZE, BUCKET_ALLOC_REGION_SIZE_LOG2, BlockDevice, BlockRef, BtreeKind, BucketAllocTable, BucketAllocator, BucketKind, CheckpointHint,
    DiskAddressing, FreespaceLru, IdKind, NodePtr, RootList, StorageError, Superblock, WritePoints,
    region::{PlacedNode, RegionParams},
};
use std::collections::BTreeMap;
use mimisbrunnr_types::{
    ChangeInterest, DiskId, ObjectId, Query, SubscriptionId, TagId, Value,
};
use mimisbrunnr_unix::PathProjection;
use mimisbrunnr_journal::{Checkpoint, Durability, OntologyDelete, OntologyPut, Wal, WalEntry, WalOp, WalOpKind};
use mimisbrunnr_watch::{Retention, SubscriptionEngine};
use serde::{Deserialize, Serialize};

use crate::{
    Engine, EngineError, IndexNode, OpKind, OpLog,
    engine::BlobWriteResult,
    wal_proj::{project_op, replay_wal_op},
};

/// The primary disk seen through the block cache.
pub type PrimaryDevice = BlockCache<Arc<dyn BlockDevice>>;

/// Blocks the host's cache holds by default: 64 MiB.
pub const HOST_CACHE_BLOCKS: usize = 16 * 1024;

/// The installer of the core ontology a pool is created with.
const CORE_INSTALLER: &str = "system";

fn cached(device: Arc<dyn BlockDevice>) -> Arc<PrimaryDevice> {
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
    /// The regions trees kept as one region moved to since the last checkpoint, by tree kind:
    /// the next root's.
    placed: BTreeMap<u16, PlacedRegion>,
    /// Every region of the journaled trees the committed root reaches: those a tree no longer
    /// takes are freed once a checkpoint commits its new root.
    committed_tree_regions: HashMap<BlockRef, u8>,
    /// The regions of each disk's committed bucket alloc table, freed once a checkpoint
    /// commits a descriptor rooting another.
    committed_table_regions: BTreeMap<DiskId, Vec<BlockRef>>,
    /// The committed root list: the newest durable `Checkpoint` entry's (JOURNAL-DESIGN§1.5).
    root: RootList,
    /// Where that entry's jset is: the hint [`Self::close`] writes into the superblock.
    hint: CheckpointHint,
    /// Valid jsets mount read from the superblock's hint; `None` when it recovered the journal
    /// whole.
    jsets_read_at_mount: Option<usize>,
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
    blobs: HashMap<u64, Vec<u8>>,
}

impl DiskEngine {
    // -------------------------------------------------------------------
    // Construction.
    // -------------------------------------------------------------------

    /// Format a new pool on `setup`'s devices, initialise the engine on top of it, install the
    /// core ontology and commit it all with a checkpoint, so the disk descriptors are stored.
    pub fn create(setup: PoolSetup) -> Result<Self, EngineError> {
        trace!("DiskEngine::create {} disk(s)", setup.disks.len());
        // 1. Create + format every disk in the pool.
        Self::create_on(PoolManager::create(setup)?)
    }

    /// [`Self::create`] on a pool just created, such as one on `MemoryDevice`s
    /// ([`PoolManager::create_with`]).
    pub fn create_on(pool: PoolManager) -> Result<Self, EngineError> {
        let node_id = pool.node_id();
        // 2. The journal disk's runtime view.
        let primary_dev = cached(
            pool.runtime(pool.journal_disk()).ok_or(EngineError::Pool(mimisbrunnr_pool::PoolError::JournalDiskMissing))?.device.clone(),
        );

        // 3. Read the superblock written by `PoolManager::create`.
        let superblock = Superblock::open(primary_dev.as_ref())?;
        // 4. Start the journal in the superblock's journal buckets.
        let wal = Wal::format(
            primary_dev.as_ref(),
            superblock.bucket_size_log2,
            superblock.journal_buckets(),
        )?;

        // 5. Build empty engine.
        let engine = Engine::new(node_id);

        // 6. The root list is empty until a checkpoint names each tree written (ENGINE-DESIGN
        //    §1.2); the superblock's hint names no checkpoint, so mount recovers the journal.
        let root = RootList::new(METADATA_REPLICAS)?;

        let mut disk_engine = Self {
            engine,
            blobs: HashMap::new(),
            pool,
            primary_device: primary_dev,
            superblock,
            wal,
            read_only: false,
            pressure_hook: None,
            flushed_bytes_since_checkpoint: 0,
            write_points: WritePoints::new(),
            placed: BTreeMap::new(),
            committed_tree_regions: HashMap::new(),
            committed_table_regions: BTreeMap::new(),
            root,
            hint: CheckpointHint::default(),
            jsets_read_at_mount: None,
        };
        // 8. Every pool starts with the core ontology (ONTOLOGY-DESIGN "Modules").
        disk_engine.install_compiled_module(mimisbrunnr_ontology::core_module()?, CORE_INSTALLER, Durability::Sync)?;
        // 9. The disk descriptors and pool state are stored only by a checkpoint.
        disk_engine.checkpoint()?;
        Ok(disk_engine)
    }

    /// Open the pool `devices` make up (in any order), replay the journal, restore index state.
    pub fn open(devices: &[DeviceSpec]) -> Result<Self, EngineError> {
        Self::open_devices(devices, false)
    }

    /// [`Self::open`] on a pool already opened, such as one on `MemoryDevice`s
    /// ([`PoolManager::open_with`]).
    pub fn open_on(pool: PoolManager) -> Result<Self, EngineError> {
        Self::mount(pool, false)
    }

    /// Open the pool for **read-only** inspection: its devices and journal read-only, the
    /// journal replayed only against the in-memory engine, and every mutation method returning
    /// [`EngineError::ReadOnly`].
    pub fn open_read_only(devices: &[DeviceSpec]) -> Result<Self, EngineError> {
        Self::open_devices(devices, true)
    }

    fn open_devices(devices: &[DeviceSpec], read_only: bool) -> Result<Self, EngineError> {
        trace!("DiskEngine::open {} device(s) read_only={read_only}", devices.len());
        Self::mount(PoolManager::open(devices, read_only)?, read_only)
    }

    fn mount(pool: PoolManager, read_only: bool) -> Result<Self, EngineError> {
        let primary_dev = cached(
            pool.runtime(pool.journal_disk()).ok_or(EngineError::Pool(mimisbrunnr_pool::PoolError::JournalDiskMissing))?.device.clone(),
        );

        let superblock = Superblock::open(primary_dev.as_ref())?;
        let (mut wal, entries, jsets_read_at_mount) = mount_journal(primary_dev.as_ref(), &superblock, read_only)?;
        let root = find_committed_root(&entries)?;
        if !read_only {
            // Later jsets name it as the oldest replay needs, though the journal's last ones may not.
            wal.checkpoint(root.lsn)?;
        }

        let mut engine = Engine::new(pool.node_id());

        // 1a. The trees the committed root names.
        load_all_regions(&mut engine, &primary_dev, primary_addressing(&superblock), &root)?;

        // 1b. Restore everything else from the legacy CBOR blob (if any).
        let index_blob = read_index_blob(primary_dev.as_ref())?;
        let mut blobs: HashMap<u64, Vec<u8>> = HashMap::new();
        if let Some(blob) = index_blob {
            blobs = blob.blobs.clone();
            apply_index_blob(&mut engine, blob);
        }
        let committed_table_regions = table_tree_regions(&engine.bucket_alloc);
        let committed_tree_regions = journaled_tree_regions(&engine);

        let mut de = Self {
            engine,
            blobs,
            pool,
            primary_device: primary_dev,
            superblock,
            wal,
            read_only,
            pressure_hook: None,
            flushed_bytes_since_checkpoint: 0,
            write_points: WritePoints::new(),
            placed: BTreeMap::new(),
            committed_tree_regions,
            committed_table_regions,
            hint: superblock.checkpoint_hint,
            root,
            jsets_read_at_mount,
        };

        // 2. Replay journal entries past the committed root, in memory alone when read-only.
        de.load_pool_state()?;
        de.replay_wal(entries)?;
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

    /// Whether a journaled tree's root moved since the last checkpoint: only a root list naming
    /// the new one reaches what the tree holds.
    fn trees_moved(&self) -> bool {
        self.engine.journaled_trees().iter().any(|(kind, tree)| self.root.get(*kind) != Some(&tree.root))
    }

    /// Record `node`'s pending changes in its trees, leaves without room moving to freshly
    /// allocated regions (ENGINE-DESIGN§1.2) the next checkpoint's root reaches.
    fn write_node(&mut self, node: IndexNode) -> Result<(), EngineError> {
        let zone_offset = INDEX_AREA_OFFSET;
        let addressing = primary_addressing(&self.superblock);
        let shared: Arc<dyn BlockDevice> = Arc::clone(&self.primary_device) as _;
        // The runs' `journal_seq`: every change is journaled by now, and any later checkpoint is
        // newer (JOURNAL-DESIGN§1.4). Changes no entry was noted for, a rule's, count too.
        self.engine.note_journaled(self.newest_lsn());
        let mut place = node_placer(
            &mut self.engine.bucket_alloc,
            &mut self.write_points,
            RegionGeometry::of(&self.superblock),
            self.wal.next_lsn(),
        );
        match node {
            IndexNode::Chunks => {
                self.engine.chunk_index.flush_to_region(&shared, &mut place)?;
            }
            IndexNode::Terms => {
                self.engine.terms.flush_to_regions(&shared, &mut place)?;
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

    /// An LSN no journal entry written so far is newer than, below any later one's.
    fn newest_lsn(&self) -> u64 {
        self.wal.next_lsn().saturating_sub(1)
    }

    /// Flush `node` apart from a checkpoint (JOURNAL-DESIGN§1.4): its journaled changes are
    /// made durable first, then appended as a run to its region, and its pin clears. A
    /// reopen before the next checkpoint leaves the run out and replays its entries
    /// (BTREE-DESIGN§1.2). Returns the bytes written.
    pub fn flush_node(&mut self, node: IndexNode) -> Result<u64, EngineError> {
        if self.read_only {
            return Err(EngineError::ReadOnly);
        }
        self.commit()?;
        let before = self.engine.node_blocks(node);
        self.write_node(node)?;
        if self.trees_moved() || !self.placed.is_empty() || self.engine.forward_index.has_left_chains() {
            // Only a root reaching the regions moved to may let the pin go, and only one no
            // longer naming the chains left frees their slots of the small overflow area.
            self.checkpoint()?;
            return Ok(self.engine.node_blocks(node).saturating_sub(before) * 4096);
        }
        self.wal.set_pins(self.engine.journal_pins());
        // shortcut: counts the node's own regions; overflow chains apart.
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

        let zone_offset = INDEX_AREA_OFFSET;

        // The forward-overflow area is the last of the index area's fixed areas.
        const _: () = assert!(INDEX_AREA_LENGTH >= FIXED_AREAS_END);

        // 1. Flush every tree: an append to its region, or a move to a freshly allocated one
        //    whose `BlockRef` the next root takes (ENGINE-DESIGN§1.2).
        for node in IndexNode::ALL {
            self.write_node(node)?;
        }
        let dev = self.primary_device.as_ref();
        let shared: Arc<dyn BlockDevice> = Arc::clone(&self.primary_device) as _;
        let mut place = node_placer(
            &mut self.engine.bucket_alloc,
            &mut self.write_points,
            RegionGeometry::of(&self.superblock),
            self.wal.next_lsn(),
        );
        self.engine.subscriptions.flush_to_region(&shared, &mut place)?;
        drop(place);
        let newest_lsn = self.newest_lsn();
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
        self.engine.ontology.flush_to_region(dev, &mut place, newest_lsn)?;
        // TODO(ENGINE5): written only once backpointers change.
        if !self.engine.backpointer_table.is_empty() || self.root.get(BtreeKind::Backpointer).is_some() {
            self.engine.backpointer_table.flush_to_region(dev, &mut place)?;
        }
        // Placement rules name tags by uid (QUERY-DESIGN§1.2).
        let ontology = &self.engine.ontology;
        self.pool.placement_rules_mut().flush_to_region(dev, &mut place, &|tag| ontology.uids.get(&tag).copied())?;
        self.pool.state_mut().flush_to_region(dev, &mut place)?;
        drop(place);

        // Each changed bucket alloc table goes whole into new regions, rooted in its disk's
        // descriptor (ALLOCATION-DESIGN§1.2); the primary disk's always, as this checkpoint
        // allocates from it. Every region is allocated before any table is written, so each
        // table counts the regions the new root reaches, its own and the descriptors' among them.
        // A table's first region is its root (`BucketAllocTable::write_to_tree`).
        let geometry = RegionGeometry::of(&self.superblock);
        let primary = geometry.addressing.disk_id;
        self.engine.bucket_alloc.entry(primary).or_default();
        let mut table_regions: BTreeMap<DiskId, Vec<BlockRef>> = self
            .engine
            .bucket_alloc
            .iter()
            .filter(|(disk_id, table)| **disk_id == primary || table.is_changed())
            .map(|(disk_id, _)| (*disk_id, Vec::new()))
            .collect();
        allocate_table_regions(&mut self.engine.bucket_alloc, &mut self.write_points, geometry, &mut table_regions)?;
        for (&disk_id, regions) in &table_regions {
            let root = *regions.first().ok_or(EngineError::NotImplemented("a bucket alloc table takes at least one region"))?;
            let descriptor = self.pool.descriptors_mut().get_mut(disk_id).ok_or(mimisbrunnr_pool::PoolError::DiskNotFound(disk_id))?;
            descriptor.buckets_root = Some(NodePtr::new(&[root])?);
        }
        let mut place = region_placer(
            &mut self.engine.bucket_alloc,
            &mut self.write_points,
            &mut self.placed,
            geometry,
            self.wal.next_lsn(),
        );
        self.pool.descriptors_mut().flush_to_region(dev, &mut place, usize::from(METADATA_REPLICAS))?;
        drop(place);
        // The descriptors' region may take the primary disk's table past its regions; added
        // regions come after each root, which stays as the descriptors name it.
        allocate_table_regions(&mut self.engine.bucket_alloc, &mut self.write_points, geometry, &mut table_regions)?;
        // The new regions count as live in the tables this checkpoint writes; should the root
        // not commit, they only leak until mount recounts live sectors.
        // TODO(ALLOCATION10): live sectors recounted from the committed root.
        let tree_regions = journaled_tree_regions(&self.engine);
        let mut allocator = geometry.allocator(&mut self.engine.bucket_alloc);
        for placed in self.placed.values() {
            allocator.region_reached(&placed.block_ref, placed.size_log2)?;
        }
        for (block_ref, size_log2) in tree_regions.iter().filter(|(block_ref, _)| !self.committed_tree_regions.contains_key(*block_ref)) {
            allocator.region_reached(block_ref, *size_log2)?;
        }
        for block_ref in table_regions.values().flatten() {
            allocator.region_reached(block_ref, BUCKET_ALLOC_REGION_SIZE_LOG2)?;
        }
        let created_lsn = self.wal.next_lsn();
        for (disk_id, regions) in table_regions {
            let table = self.engine.bucket_alloc.get_mut(&disk_id).ok_or(mimisbrunnr_pool::PoolError::DiskNotFound(disk_id))?;
            let allocated = regions.len();
            let mut regions = regions.into_iter();
            // Reaching a region changes an entry's live sectors, never its key or size, so the
            // tree takes the regions counted.
            let mut place = |_: &RegionParams| -> Result<PlacedNode, StorageError> {
                let block_ref = regions.next().ok_or(StorageError::RegionFull {
                    used: (allocated as u64 + 1) << BUCKET_ALLOC_REGION_SIZE_LOG2,
                    size: (allocated as u64) << BUCKET_ALLOC_REGION_SIZE_LOG2,
                })?;
                Ok(PlacedNode { offset: geometry.addressing.block_offset(&block_ref)?, created_lsn, block_ref })
            };
            table.write_to_tree(dev, &mut place)?;
        }
        // Freespace LRU: pool-scoped until ALLOCATION5 roots it per disk (ALLOCATION-DESIGN§1.4).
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
        if total > LEGACY_CBOR_BLOB_ROOM {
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
        // Migrated indices and tables first.
        load_all_regions(&mut self.engine, &self.primary_device, primary_addressing(&self.superblock), &self.root)?;
        self.committed_table_regions = table_tree_regions(&self.engine.bucket_alloc);
        self.committed_tree_regions = journaled_tree_regions(&self.engine);

        // Legacy CBOR blob (oplog + unix_paths + scalars + transient
        // blob map). Object/location/ontology/subscriptions/backpointer
        // fields already loaded from their dedicated regions; the
        // legacy-blob applier no longer touches them.
        if let Some(blob) = read_index_blob(self.primary_device.as_ref())? {
            self.blobs = blob.blobs.clone();
            apply_index_blob(&mut self.engine, blob);
        }
        self.load_placement_rules()
    }

    /// Load the pool state record the committed root names and put its roll-up threshold in
    /// force; before replay, so replayed paths follow the pool's threshold.
    fn load_pool_state(&mut self) -> Result<(), EngineError> {
        let state = self.root.first_copy(BtreeKind::PoolState);
        if !state.is_null() {
            let offset = block_ref_offset(state, primary_addressing(&self.superblock), &self.engine.bucket_alloc)?;
            self.pool.adopt_state(PoolState::load_from_region(self.primary_device.as_ref(), offset)?);
        }
        self.apply_default_chunking()?;
        Ok(self.engine.terms.set_rollup_threshold(self.pool.state().record.rollup_threshold)?)
    }

    /// Put the pool state record's default chunking and threshold in force for writes.
    fn apply_default_chunking(&mut self) -> Result<(), EngineError> {
        let record = &self.pool.state().record;
        self.engine.default_chunking = record
            .default_chunking
            .params()
            .ok_or(EngineError::NotImplemented("a default chunking algorithm this build does not know"))?;
        self.engine.default_chunking_threshold = record.default_chunking_threshold;
        Ok(())
    }

    /// Make an administrative change and commit it with a checkpoint (POOL-DESIGN§1.2). When
    /// the change or its checkpoint fails, it is undone in memory: the pool's administrative
    /// state is restored and the regions the checkpoint wrote for those trees are forgotten, so
    /// the next root names their committed regions and no later checkpoint commits the change.
    fn administer<T>(&mut self, change: impl FnOnce(&mut Self) -> Result<T, EngineError>) -> Result<T, EngineError> {
        if self.read_only {
            return Err(EngineError::ReadOnly);
        }
        let saved = self.pool.administrative_state();
        let error = match change(self) {
            Ok(changed) => match self.checkpoint() {
                Ok(()) => return Ok(changed),
                Err(error) => error,
            },
            Err(error) => error,
        };
        warn!("DiskEngine: administrative change undone: {error}");
        self.undo_administrative_change(saved)?;
        Err(error)
    }

    fn undo_administrative_change(&mut self, saved: AdministrativeState) -> Result<(), EngineError> {
        self.pool.restore_administrative_state(saved);
        for kind in [BtreeKind::DiskDescriptors, BtreeKind::PlacementRules, BtreeKind::PoolState] {
            self.placed.remove(&(kind as u16));
        }
        // The restored descriptors name the tables' committed regions, not ones the checkpoint
        // may have written: the next checkpoint writes every table again.
        self.engine.bucket_alloc.values_mut().for_each(BucketAllocTable::mark_changed);
        // The engine's own copies of the pool state record.
        self.apply_default_chunking()?;
        self.engine.terms.set_rollup_threshold(self.pool.state().record.rollup_threshold)?;
        Ok(())
    }

    /// Set the pool's default chunking and the size at or below which objects are never cut
    /// (POOL-DESIGN§1.2), committed with a checkpoint.
    pub fn set_default_chunking(&mut self, chunking: mimisbrunnr_types::ChunkParams, threshold: u64) -> Result<(), EngineError> {
        self.administer(|de| {
            let record = &mut de.pool.state_mut().record;
            record.default_chunking = mimisbrunnr_storage::ChunkParamsRecord::of(&chunking);
            record.default_chunking_threshold = threshold;
            de.apply_default_chunking()
        })
    }

    /// Set the pool's roll-up threshold (POOL-DESIGN§1.2), rework every hierarchical key's
    /// roll-ups to it, and commit both with a checkpoint.
    pub fn set_rollup_threshold(&mut self, threshold: u64) -> Result<(), EngineError> {
        self.administer(|de| {
            de.pool.state_mut().record.rollup_threshold = threshold;
            Ok(de.engine.terms.set_rollup_threshold(threshold)?)
        })
    }

    /// Load the disk descriptors and placement rules the committed root names, resolving the
    /// rules' tag uids through the ontology; a root without an entry leaves the pool's own.
    fn load_placement_rules(&mut self) -> Result<(), EngineError> {
        // The disk descriptors first: what the pool decided about each disk (POOL-DESIGN§1.1).
        let descriptors = self.root.first_copy(BtreeKind::DiskDescriptors);
        if !descriptors.is_null() {
            let offset = block_ref_offset(descriptors, primary_addressing(&self.superblock), &self.engine.bucket_alloc)?;
            let stored = DiskDescriptorSet::load_from_region(self.primary_device.as_ref(), offset, usize::from(METADATA_REPLICAS))?;
            self.pool.adopt_descriptors(stored)?;
            self.pool.adopt_next_disk_id(self.root.id_counter(IdKind::Disk));
        }
        let root = self.root.first_copy(BtreeKind::PlacementRules);
        if root.is_null() {
            return Ok(());
        }
        let offset = block_ref_offset(root, primary_addressing(&self.superblock), &self.engine.bucket_alloc)?;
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
        self.administer(|de| Ok(de.pool.add_placement_rule(rule)))
    }

    /// Remove a placement rule and commit with a checkpoint.
    pub fn remove_placement_rule(
        &mut self,
        id: u64,
    ) -> Result<Option<mimisbrunnr_types::PlacementRule>, EngineError> {
        if !self.read_only && self.pool.placement_rules().iter().all(|(rule_id, _)| rule_id != id) {
            return Ok(None);
        }
        self.administer(|de| Ok(de.pool.placement_rules_mut().remove(id)))
    }

    /// Replay every journal entry after the committed root's LSN against the engine, whose trees
    /// are as that root left them (JOURNAL-DESIGN§1.5).
    fn replay_wal(&mut self, entries: Vec<WalEntry>) -> Result<(), EngineError> {
        let committed_lsn = self.root.lsn;
        self.engine.last_applied_lsn = committed_lsn;
        for entry in entries.into_iter().filter(|entry| entry.lsn > committed_lsn) {
            let kind = WalOpKind::from_u8(entry.op_kind)?;
            let lsn = entry.lsn;
            // Engine-only ops; checkpoint and others are handled separately.
            if matches!(kind, WalOpKind::Checkpoint) {
                continue;
            }
            // An entry already applied is passed over; any other failure fails the mount
            // (JOURNAL-DESIGN§1.5).
            match replay_wal_op(&mut self.engine, kind, &entry.payload, lsn, entry.timestamp.physical_ns) {
                Err(EngineError::LsnAlreadyApplied(_)) => continue,
                result => result?,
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
        let table_roots_before: Vec<(DiskId, Option<NodePtr>)> =
            self.pool.descriptors().iter().map(|(disk_id, descriptor)| (disk_id, descriptor.buckets_root.clone())).collect();
        // 1. Save index state; the flushed trees' pins clear.
        self.save_index_state()?;
        self.flushed_bytes_since_checkpoint = 0;
        self.wal.set_pins(self.engine.journal_pins());

        // 2. The new root list (ENGINE-DESIGN§1.2): trees that moved take their new regions,
        //    the regions they left are freed once it commits. The bucket alloc tables are not
        //    in it: their disks' descriptors root them, and the regions they left go too.
        let mut new_root = self.root.clone();
        new_root.lsn = self.wal.next_lsn();
        let mut replaced = Vec::new();
        for (kind, placed) in &self.placed {
            let tree = BtreeKind::from_u16(*kind)?;
            if let Some(left) = new_root.get(tree) {
                replaced.extend(left.copies().iter().map(|&block_ref| PlacedRegion { block_ref, size_log2: placed.size_log2 }));
            }
            new_root.set(tree, NodePtr::new(&[placed.block_ref])?)?;
        }
        for (kind, tree) in self.engine.journaled_trees() {
            new_root.set(kind, tree.root)?;
        }
        let tree_regions = journaled_tree_regions(&self.engine);
        let left = self.committed_tree_regions.iter().filter(|(block_ref, _)| !tree_regions.contains_key(*block_ref));
        replaced.extend(left.map(|(&block_ref, &size_log2)| PlacedRegion { block_ref, size_log2 }));
        let mut rerooted_tables = Vec::new();
        for (disk_id, before) in table_roots_before {
            let now = self.pool.descriptors().get(disk_id).and_then(|descriptor| descriptor.buckets_root.as_ref());
            if before.as_ref() != now {
                let left = self.committed_table_regions.get(&disk_id).into_iter().flatten();
                replaced.extend(left.map(|&block_ref| PlacedRegion { block_ref, size_log2: BUCKET_ALLOC_REGION_SIZE_LOG2 }));
                rerooted_tables.push((disk_id, now.is_some()));
            }
        }
        new_root.set_id_counter(IdKind::Term, self.engine.terms.next_term_id());
        new_root.set_id_counter(IdKind::Disk, self.pool.next_disk_id());
        // TODO(ENGINE7): every other id counter.

        // 3. Commit: the root is committed once the jset holding its `Checkpoint` entry is
        //    durable (JOURNAL-DESIGN§1.5); the superblock is not written.
        let checkpoint = WalOp::Checkpoint(Checkpoint { gc_reserve_buckets: 0, roots: new_root.clone() });
        let lsn = self.wal.append(self.primary_device.as_ref(), &checkpoint, self.engine.clock.now())?;
        let (journal_index, sector) = self.wal.jset_position(lsn).ok_or(EngineError::NotImplemented(
            "the checkpoint entry's jset is not the newest written",
        ))?;
        self.hint = CheckpointHint { lsn, journal_index, sector, _reserved: 0 };

        // 4. Later jsets name this checkpoint's as the oldest replay needs.
        self.wal.checkpoint(lsn)?;
        new_root.lsn = lsn;
        self.root = new_root;
        self.placed.clear();
        self.committed_tree_regions = tree_regions;
        self.engine.forward_index.checkpoint_committed();
        for (disk_id, rooted) in rerooted_tables {
            match self.engine.bucket_alloc.get(&disk_id).filter(|_| rooted) {
                Some(table) => self.committed_table_regions.insert(disk_id, table.tree_regions().to_vec()),
                None => self.committed_table_regions.remove(&disk_id),
            };
        }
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

    /// Clean unmount (JOURNAL-DESIGN§1.5): checkpoint, then write where its entry's jset is into
    /// every superblock copy as the hint the next mount reads alone, with nothing after it to
    /// replay. A read-only engine just closes.
    pub fn close(mut self) -> Result<(), EngineError> {
        if self.read_only {
            return Ok(());
        }
        self.checkpoint()?;
        let hint = self.hint;
        self.superblock.write_hint(self.primary_device.as_ref(), hint)?;
        Ok(())
    }

    /// The committed root list: the newest durable checkpoint's (JOURNAL-DESIGN§1.5).
    pub fn committed_root(&self) -> &RootList {
        &self.root
    }

    /// Valid jsets mount read from the superblock's checkpoint hint: 1 after a clean unmount;
    /// `None` when it recovered the journal whole.
    pub fn jsets_read_at_mount(&self) -> Option<usize> {
        self.jsets_read_at_mount
    }

    // -------------------------------------------------------------------
    // Disk lifecycle proxies.
    // -------------------------------------------------------------------

    /// Add a disk on `disk.device`, committed by a checkpoint; returns its disk id.
    pub fn add_disk(&mut self, disk: DiskSetup) -> Result<DiskId, EngineError> {
        self.administer(|de| Ok(de.pool.add_disk(disk)?))
    }

    /// Begin removing disk `id` (its descriptor goes `Draining`), committed by a checkpoint.
    pub fn remove_disk(&mut self, id: DiskId) -> Result<(), EngineError> {
        self.administer(|de| Ok(de.pool.remove_disk(id)?))
    }

    /// Set disk `id`'s tier, committed by a checkpoint; no superblock is written.
    pub fn set_disk_tier(&mut self, id: DiskId, tier: mimisbrunnr_types::StorageTier) -> Result<(), EngineError> {
        self.administer(|de| Ok(de.pool.set_tier(id, tier)?))
    }

    /// The pool's status, each disk's used bytes its alloc table's live sectors.
    pub fn pool_status(&self) -> PoolStatus {
        let mut status = self.pool.status();
        status.count_used(|disk_id| self.engine.bucket_alloc.get(&disk_id).map_or(0, BucketAllocTable::live_bytes));
        status
    }

    pub fn status(&self) -> Result<EngineStatus, EngineError> {
        Ok(EngineStatus {
            pool: self.pool_status(),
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
            return Ok(BlobWriteResult { content_hash, original_size: size, stored_size: size, data: plaintext.to_vec(), chunking: None });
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
        let wal_op = project_op(op, mutated_at.physical_ns);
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
/// Each tree is read from the region its root-list entry names (ENGINE-DESIGN§1.2); a tree
/// the list does not name loads empty. Each disk's bucket alloc table is read from the tree
/// its committed descriptor's `buckets_root` names (ALLOCATION-DESIGN§1.2); the freespace LRU
/// from its fixed area (TODO(ALLOCATION5)).
fn load_all_regions(
    engine: &mut Engine,
    device: &Arc<PrimaryDevice>,
    addressing: DiskAddressing,
    root: &RootList,
) -> Result<(), EngineError> {
    // The bucket alloc tables first, from the committed descriptors: every root slot, the
    // descriptors' and every node of the tables included, is checked against their resident
    // generations once they are loaded.
    let mut tables = BTreeMap::new();
    let descriptors_ref = root.first_copy(BtreeKind::DiskDescriptors);
    if !descriptors_ref.is_null() {
        let offset = addressing.block_offset(&descriptors_ref)?;
        let descriptors = DiskDescriptorSet::load_from_region(device.as_ref(), offset, usize::from(METADATA_REPLICAS))?;
        let on_primary = |copy: &BlockRef| addressing.block_offset(copy).map(|_| (device.as_ref(), addressing.bucket_size_log2));
        for (disk_id, descriptor) in descriptors.iter() {
            if let Some(table_root) = &descriptor.buckets_root {
                tables.insert(disk_id, BucketAllocTable::load_from_tree(on_primary, table_root, descriptor.bucket_count)?);
            }
        }
    }
    for table_ref in tables.values().flat_map(BucketAllocTable::tree_regions) {
        block_ref_offset(*table_ref, addressing, &tables)?;
    }
    // The region `root` names for `tree`, or `None` for a tree never written.
    let region = |tree: BtreeKind| -> Result<Option<u64>, EngineError> {
        let block_ref = root.first_copy(tree);
        if block_ref.is_null() { Ok(None) } else { Ok(Some(block_ref_offset(block_ref, addressing, &tables)?)) }
    };
    region(BtreeKind::DiskDescriptors)?;
    // The journaled trees, every copy their pointers name checked before it is read.
    let shared: Arc<dyn BlockDevice> = Arc::clone(device) as _;
    let check = |copy: &BlockRef| block_ref_offset(*copy, addressing, &tables).map(|_| addressing.bucket_size_log2);
    engine.chunk_index = match root.get(BtreeKind::ChunkIndex) {
        Some(tree) => ChunkIndex::load_from_tree(&shared, &check, tree, root.lsn)?,
        None => ChunkIndex::default(),
    };
    engine.terms = TermIndex::load_from_trees(
        &shared,
        &check,
        root.get(BtreeKind::TermDictionary),
        root.get(BtreeKind::TermTable),
        root.get(BtreeKind::Postings),
        root.id_counter(IdKind::Term),
        root.lsn,
    )?;
    engine.forward_index = match root.get(BtreeKind::Forward) {
        Some(tree) => ForwardIndex::load_from_tree(&shared, addressing, &check, tree, root.lsn)?,
        None => ForwardIndex::default(),
    };
    engine.sequences = match root.get(BtreeKind::Sequences) {
        Some(tree) => SequenceIndex::load_from_tree(&shared, &check, tree, root.lsn)?,
        None => SequenceIndex::default(),
    };
    engine.object_table = match region(BtreeKind::ObjectTable)? {
        Some(offset) => ObjectTable::load_from_region(device, offset)?,
        None => ObjectTable::default(),
    };
    engine.ontology = match region(BtreeKind::Ontology)? {
        Some(offset) => OntologyState::load_from_region(device, offset, root.lsn)?,
        None => OntologyState::default(),
    };
    engine.refresh_closures()?;
    engine.subscriptions = match root.get(BtreeKind::Subscriptions) {
        Some(tree) => SubscriptionEngine::load_from_tree(&shared, &check, tree, root.lsn)?,
        None => SubscriptionEngine::default(),
    };
    engine.backpointer_table = match region(BtreeKind::Backpointer)? {
        Some(offset) => BackpointerTable::load_from_region(device, offset)?,
        None => BackpointerTable::default(),
    };
    engine.bucket_alloc = tables;
    engine.freespace_lru = FreespaceLru::load_from_region(device, INDEX_AREA_OFFSET + FREESPACE_LRU_REGION_OFFSET)?;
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
        blobs: blobs.clone(),
    })
}

fn read_index_blob(device: &dyn BlockDevice) -> Result<Option<IndexBlob>, EngineError> {
    let zone_offset = INDEX_AREA_OFFSET;
    let blob_offset = zone_offset + LEGACY_CBOR_BLOB_OFFSET;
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
    if payload_len + 8 > LEGACY_CBOR_BLOB_ROOM {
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
    // Counters. The blob is written in place, so after a crash it can be ahead of the trees:
    // an object it counts may be one replay is about to create.
    engine.raise_next_oid_local(blob.next_oid_local);
    // TODO(ENGINE7): the `Tag` counter of the root list head. The ontology
    // load set a floor above every live tag; the blob restores a higher
    // counter when the newest tags were removed.
    engine.ontology.next_tag_id = engine.ontology.next_tag_id.max(blob.next_tag_id);
}

