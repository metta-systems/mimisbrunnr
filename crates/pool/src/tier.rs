//! Live `PoolManager` — orchestrates a multi-disk pool's lifecycle.
//!
//! Owns:
//!
//! - Open file-backed devices for every disk in the [`crate::PoolConfig`]; a disk whose device
//!   is absent is `Faulted` while the pool is open (POOL-DESIGN§1.1).
//! - Format / validate per-disk [`Superblock`]s.
//! - Every disk's [`DiskDescriptor`], persisted by the engine checkpoint in the
//!   `DiskDescriptors` tree (POOL-DESIGN§1.1).
//! - The primary disk's [`PoolStateRoot`] block of pool-wide scalars (until POOL3).
//! - The placement rules, persisted by the engine checkpoint (POOL-DESIGN§1.3).
//!
//! The full placement-rule evaluator and rebalancing/drain machinery from
//! SPECIFICATION-DESIGN§8.4 are tagged as TODO for later phases — this module gives the
//! **disk-level** lifecycle (create / open / add / remove / status / pick).

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::Arc,
};

use {
    log::{trace, warn},
    mimisbrunnr_storage::{BLOCK_SIZE, BlockDevice, BucketKind, FileBlockDevice, Superblock, SuperblockIdentity},
    mimisbrunnr_types::{DiskId, DiskState, MediaType, NodeId, PlacementRule, StorageTier},
};

use crate::{
    config::{DiskConfigEntry, PoolConfig},
    disk::{DiskDescriptor, DiskDescriptorSet},
    error::PoolError,
    placement::PlacementRuleSet,
    pool::PoolStateRoot,
};

/// Fixed byte offset of the `PoolStateRoot` block on the primary disk, after the leading
/// superblock copies at 0 and 4 KiB.
// TODO(POOL3): the `PoolStateRecord` in the `PoolState` tree the root list names.
pub const POOL_STATE_ROOT_OFFSET: u64 = (BLOCK_SIZE as u64) * 4;

/// Format-time defaults shared across freshly-created disks.
const FMT_BUCKET_SIZE_LOG2: u8 = 20; // 1 MiB buckets
/// Bucket 0 holds the first two superblock copies (ENGINE-DESIGN§1.1).
const FMT_FIRST_USABLE_BUCKET: u32 = 1;
/// The primary disk's journal (JOURNAL-DESIGN§1.1): buckets 1–4, right after the superblock's.
// TODO(ENGINE4): the allocator places journal buckets as `Journal` buckets.
const FMT_JOURNAL_BUCKETS: [u32; 4] = [1, 2, 3, 4];
/// The primary disk's fixed index area, after the journal: the postings, forward-overflow,
/// bucket-alloc and freespace areas and the legacy blob the engine places in it.
// TODO(ENGINE4): allocated regions in place of the fixed area.
pub const INDEX_AREA_OFFSET: u64 = (FMT_JOURNAL_BUCKETS.len() as u64 + 1) << FMT_BUCKET_SIZE_LOG2; // 5 MiB
/// Length of [`INDEX_AREA_OFFSET`]'s area.
pub const INDEX_AREA_LENGTH: u64 = 32 * 1024 * 1024;
const FMT_FORMAT_VERSION: u32 = 1;

/// Live runtime view of one present disk in the pool.
pub struct DiskRuntime {
    pub config: DiskConfigEntry,
    pub device: Arc<FileBlockDevice>,
    /// Cached active superblock copy, populated when the runtime is opened
    /// or freshly formatted. Used by inspectors (e.g. `analyze`) to render
    /// per-disk header info without re-reading the device.
    pub superblock: Superblock,
}

impl DiskRuntime {
    /// The device's capacity in buckets, as its superblock's geometry counts them.
    fn bucket_count(&self) -> u32 {
        u32::try_from(self.device.capacity() >> self.superblock.bucket_size_log2).unwrap_or(u32::MAX)
    }
}

impl std::fmt::Debug for DiskRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiskRuntime").field("config", &self.config).finish_non_exhaustive()
    }
}

/// Per-tier capacity / used totals.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TierBreakdown {
    pub disk_count: u32,
    pub capacity_bytes: u64,
    pub used_bytes: u64,
}

/// One disk in a [`PoolStatus`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskStatus {
    pub disk_id: DiskId,
    /// `Faulted` while its device is absent.
    pub state: DiskState,
    pub media_type: MediaType,
    pub tier: StorageTier,
    /// From the device when present, else from the descriptor's `bucket_count`.
    pub capacity_bytes: u64,
    pub used_bytes: u64,
    pub present: bool,
}

/// Capacity / health snapshot of the pool.
#[derive(Debug, Clone)]
pub struct PoolStatus {
    pub node_id: NodeId,
    pub disk_count: u32,
    pub total_capacity: u64,
    pub total_used: u64,
    pub disks: Vec<DiskStatus>,
    pub by_tier: BTreeMap<StorageTier, TierBreakdown>,
    pub faulted_disks: Vec<DiskId>,
}

/// Live pool orchestrator.
#[derive(Debug)]
pub struct PoolManager {
    config: PoolConfig,
    /// The disks whose devices are open.
    disks: BTreeMap<DiskId, DiskRuntime>,
    /// The disks of the pool whose devices are absent: `Faulted` while the pool is open.
    missing: BTreeSet<DiskId>,
    descriptors: DiskDescriptorSet,
    placement_rules: PlacementRuleSet,
}

impl PoolManager {
    // --------------------------------------------------------------
    // Construction
    // --------------------------------------------------------------

    /// Create a fresh pool from `config`: format every disk's superblock, the primary disk with
    /// the journal, and describe each disk.
    pub fn create(config: PoolConfig) -> Result<Self, PoolError> {
        if config.disks.is_empty() {
            return Err(PoolError::EmptyPool);
        }
        let mut seen = BTreeSet::new();
        for entry in &config.disks {
            if !seen.insert(entry.id) {
                return Err(PoolError::DuplicateDiskId(entry.id));
            }
        }

        let mut mgr = Self {
            config: config.clone(),
            disks: BTreeMap::new(),
            missing: BTreeSet::new(),
            descriptors: DiskDescriptorSet::default(),
            placement_rules: PlacementRuleSet::default(),
        };
        // TODO(POOL12): the journal stays where its superblock lists it, not on the lowest id.
        let primary_id = config.primary().map(|primary| primary.id);
        for entry in &config.disks {
            let journal_buckets: &[u32] = if Some(entry.id) == primary_id { &FMT_JOURNAL_BUCKETS } else { &[] };
            mgr.attach(entry.clone(), Self::open_or_format_disk(entry, config.node_id, true, journal_buckets)?);
        }
        mgr.write_pool_state_root()?;
        Ok(mgr)
    }

    /// Open the pool `config` lists. Each present disk must carry a superblock with the pool's
    /// `node_id` and its `disk_id`; a disk whose device is absent is `Faulted` while the pool
    /// is open, but the primary disk, which holds the journal, must be present.
    pub fn open(config: PoolConfig) -> Result<Self, PoolError> {
        let primary_id = config.primary().ok_or(PoolError::EmptyPool)?.id;
        let mut mgr = Self {
            config: config.clone(),
            disks: BTreeMap::new(),
            missing: BTreeSet::new(),
            descriptors: DiskDescriptorSet::default(),
            placement_rules: PlacementRuleSet::default(),
        };
        for entry in &config.disks {
            if !entry.path.exists() {
                if entry.id == primary_id {
                    return Err(PoolError::JournalDiskMissing(entry.id));
                }
                warn!("PoolManager::open disk {} at {} is missing: Faulted", entry.id, entry.path.display());
                mgr.missing.insert(entry.id);
                // Until the engine supplies the stored descriptor, the configured one.
                mgr.descriptors.insert(
                    entry.id,
                    DiskDescriptor::new([0; 16], entry.media_type, entry.tier, (entry.capacity_bytes >> FMT_BUCKET_SIZE_LOG2) as u32),
                );
                continue;
            }
            mgr.attach(entry.clone(), Self::open_or_format_disk(entry, config.node_id, false, &[])?);
        }
        PoolStateRoot::read(mgr.disks[&primary_id].device.as_ref(), POOL_STATE_ROOT_OFFSET)?;
        Ok(mgr)
    }

    /// Register a present disk, describing it from its configuration when no descriptor has it.
    fn attach(&mut self, entry: DiskConfigEntry, (device, superblock): (Arc<FileBlockDevice>, Superblock)) {
        let runtime = DiskRuntime { config: entry, device, superblock };
        let descriptor = DiskDescriptor::new(
            runtime.superblock.disk_uuid,
            runtime.config.media_type,
            runtime.config.tier,
            runtime.bucket_count(),
        );
        self.descriptors.insert(runtime.config.id, descriptor);
        self.disks.insert(runtime.config.id, runtime);
    }

    /// Take the descriptors the root list's `DiskDescriptors` tree holds (POOL-DESIGN§1.1). Each
    /// present disk's descriptor must name its device's `disk_uuid`; its `bucket_count` follows
    /// the device's capacity, refreshed at the next checkpoint. A configured disk without a
    /// stored descriptor keeps the one opening gave it.
    pub fn adopt_descriptors(&mut self, stored: DiskDescriptorSet) -> Result<(), PoolError> {
        let mut adopted = stored;
        for (disk_id, runtime) in &self.disks {
            match adopted.get_mut(*disk_id) {
                Some(descriptor) => {
                    if descriptor.disk_uuid != runtime.superblock.disk_uuid {
                        return Err(PoolError::ForeignDisk(*disk_id));
                    }
                    descriptor.bucket_count = runtime.bucket_count();
                }
                None => adopted.insert(*disk_id, self.descriptors.get(*disk_id).cloned().expect("attached disks are described")),
            }
        }
        for disk_id in &self.missing {
            if adopted.get(*disk_id).is_none() {
                adopted.insert(*disk_id, self.descriptors.get(*disk_id).cloned().expect("missing disks are described"));
            }
        }
        self.descriptors = adopted;
        Ok(())
    }

    /// Open `entry`'s disk, or format it first when `format`; a formatted disk carries the
    /// journal in `journal_buckets` (empty for none).
    fn open_or_format_disk(
        entry: &DiskConfigEntry,
        node_id: NodeId,
        format: bool,
        journal_buckets: &[u32],
    ) -> Result<(Arc<FileBlockDevice>, Superblock), PoolError> {
        trace!("open_or_format_disk id={} path={} format={}", entry.id, entry.path.display(), format);
        let dev = if format {
            FileBlockDevice::open(&entry.path, entry.capacity_bytes)?
        } else {
            FileBlockDevice::open(&entry.path, 0)?
        };
        if format {
            Superblock::format(
                &dev,
                SuperblockIdentity {
                    fs_uuid: uuid_for(node_id, None),
                    disk_uuid: uuid_for(node_id, Some(entry.id)),
                    node_id,
                    disk_id: entry.id,
                    bucket_size_log2: FMT_BUCKET_SIZE_LOG2,
                    first_usable_bucket: FMT_FIRST_USABLE_BUCKET,
                    journal_buckets,
                    format_version: FMT_FORMAT_VERSION,
                },
            )?;
        }
        let sb = Superblock::open(&dev)?;
        if !format {
            if sb.node_id() != node_id {
                return Err(PoolError::NodeIdMismatch { disk: entry.id, pool: node_id, disk_says: sb.node_id() });
            }
            if sb.disk_id() != entry.id {
                return Err(PoolError::DiskIdMismatch { expected: entry.id, actual: sb.disk_id() });
            }
        }
        Ok((Arc::new(dev), sb))
    }

    // --------------------------------------------------------------
    // Disk lifecycle
    // --------------------------------------------------------------

    /// Add a disk to the pool: format its superblock and describe it. The descriptor is
    /// persisted by the next checkpoint.
    pub fn add_disk(&mut self, entry: DiskConfigEntry) -> Result<DiskId, PoolError> {
        if self.descriptors.get(entry.id).is_some() {
            return Err(PoolError::DuplicateDiskId(entry.id));
        }
        let opened = Self::open_or_format_disk(&entry, self.config.node_id, true, &[])?;
        let id = entry.id;
        self.config.disks.push(entry.clone());
        self.attach(entry, opened);
        self.write_pool_state_root()?;
        Ok(id)
    }

    /// Begin removing a disk: its descriptor goes `Draining`. No data moves yet.
    //
    // TODO(POOL6): evacuate per SPECIFICATION-DESIGN§8.4 (backpointer scan,
    // placement-rule re-evaluation, migration, then `state = Removed`).
    pub fn remove_disk(&mut self, disk_id: DiskId) -> Result<(), PoolError> {
        let descriptor = self.descriptors.get_mut(disk_id).ok_or(PoolError::DiskNotFound(disk_id))?;
        descriptor.state = DiskState::Draining;
        warn!("PoolManager::remove_disk(id={disk_id}) — marks Draining but does not migrate data");
        Ok(())
    }

    /// Set a disk's tier. It lives in the descriptor alone, so no superblock is written.
    pub fn set_tier(&mut self, disk_id: DiskId, tier: StorageTier) -> Result<(), PoolError> {
        self.descriptors.get_mut(disk_id).ok_or(PoolError::DiskNotFound(disk_id))?.tier = tier;
        Ok(())
    }

    // --------------------------------------------------------------
    // Status / queries
    // --------------------------------------------------------------

    /// The disk's state while the pool is open: `Faulted` when its device is absent.
    fn live_state(&self, disk_id: DiskId, descriptor: &DiskDescriptor) -> DiskState {
        if self.missing.contains(&disk_id) { DiskState::Faulted } else { descriptor.state }
    }

    /// Snapshot of pool capacity / health, one entry per descriptor.
    // TODO(ALLOCATION4): used bytes from each disk's alloc table.
    pub fn status(&self) -> PoolStatus {
        let primary_log2 = self.disks.values().next().map_or(FMT_BUCKET_SIZE_LOG2, |runtime| runtime.superblock.bucket_size_log2);
        let mut disks = Vec::with_capacity(self.descriptors.len());
        let mut by_tier: BTreeMap<StorageTier, TierBreakdown> = BTreeMap::new();
        for (disk_id, descriptor) in self.descriptors.iter() {
            let capacity_bytes = match self.disks.get(&disk_id) {
                Some(runtime) => runtime.device.capacity(),
                None => u64::from(descriptor.bucket_count) << primary_log2,
            };
            let state = self.live_state(disk_id, descriptor);
            let tier_totals = by_tier.entry(descriptor.tier).or_default();
            tier_totals.disk_count += 1;
            tier_totals.capacity_bytes = tier_totals.capacity_bytes.saturating_add(capacity_bytes);
            disks.push(DiskStatus {
                disk_id,
                state,
                media_type: descriptor.media_type,
                tier: descriptor.tier,
                capacity_bytes,
                used_bytes: 0,
                present: self.disks.contains_key(&disk_id),
            });
        }
        PoolStatus {
            node_id: self.config.node_id,
            disk_count: disks.len() as u32,
            total_capacity: disks.iter().map(|disk| disk.capacity_bytes).sum(),
            total_used: 0,
            faulted_disks: disks.iter().filter(|disk| disk.state == DiskState::Faulted).map(|disk| disk.disk_id).collect(),
            disks,
            by_tier,
        }
    }

    /// Every disk's descriptor.
    pub fn descriptors(&self) -> &DiskDescriptorSet {
        &self.descriptors
    }

    /// The descriptors, for persistence by the engine checkpoint.
    pub fn descriptors_mut(&mut self) -> &mut DiskDescriptorSet {
        &mut self.descriptors
    }

    /// All registered placement rules, by rule id.
    pub fn placement_rules(&self) -> &PlacementRuleSet {
        &self.placement_rules
    }

    /// The rule set, for persistence by the engine checkpoint.
    pub fn placement_rules_mut(&mut self) -> &mut PlacementRuleSet {
        &mut self.placement_rules
    }

    /// Add a placement rule; returns its rule id.
    pub fn add_placement_rule(&mut self, rule: PlacementRule) -> u64 {
        self.placement_rules.add(rule)
    }

    /// Pool's TOML-serialisable config view.
    pub fn config(&self) -> &PoolConfig {
        &self.config
    }

    /// Borrow the runtime view of a present disk.
    pub fn runtime(&self, disk_id: DiskId) -> Option<&DiskRuntime> {
        self.disks.get(&disk_id)
    }

    /// Borrow the cached superblock of a present disk.
    pub fn disk_superblock(&self, disk_id: DiskId) -> Option<&Superblock> {
        self.disks.get(&disk_id).map(|rt| &rt.superblock)
    }

    /// Pick a disk for new data of `data_type` in tier `tier_pref`: the present `Online` disk
    /// of that tier with the most capacity, or `None`.
    //
    // TODO(POOL4): full placement-rule evaluator per
    // SPECIFICATION-DESIGN§8.3 (Pin > Prefer > Replicate > AutoTier > defaults).
    pub fn pick_disk(&self, tier_pref: StorageTier, _kind: BucketKind) -> Option<DiskId> {
        self.disks
            .iter()
            .filter(|(disk_id, _)| {
                self.descriptors.get(**disk_id).is_some_and(|descriptor| {
                    self.live_state(**disk_id, descriptor) == DiskState::Online && descriptor.tier == tier_pref
                })
            })
            .max_by_key(|(disk_id, runtime)| (runtime.device.capacity(), std::cmp::Reverse(**disk_id)))
            .map(|(disk_id, _)| *disk_id)
    }

    // --------------------------------------------------------------
    // Persistence
    // --------------------------------------------------------------

    /// Write the pool-wide scalars on the primary disk.
    pub fn commit(&mut self) -> Result<(), PoolError> {
        self.write_pool_state_root()
    }

    /// Persist the manager's authoritative [`PoolConfig`] to `path` as TOML.
    pub fn save_config(&self, path: &Path) -> Result<(), PoolError> {
        self.config.save_toml(path)
    }

    fn write_pool_state_root(&mut self) -> Result<(), PoolError> {
        let primary_id = self.config.primary().ok_or(PoolError::EmptyPool)?.id;
        let mut psr = PoolStateRoot::new_blank();
        psr.disk_count = self.descriptors.len() as u32;
        psr.cluster_node_count = 1; // single-node clusters in this phase
        let primary_dev = self.disks.get(&primary_id).ok_or(PoolError::DiskNotFound(primary_id))?.device.clone();
        psr.write(primary_dev.as_ref(), POOL_STATE_ROOT_OFFSET)?;
        primary_dev.sync()?;
        Ok(())
    }
}

/// The pool's identity (`disk` `None`) or one disk's, derived from the node and disk ids.
// TODO(POOL7): identities generated at format, the pool assembled by them.
fn uuid_for(node_id: NodeId, disk: Option<DiskId>) -> [u8; 16] {
    let mut uuid = [0u8; 16];
    uuid[..2].copy_from_slice(&node_id.to_le_bytes());
    uuid[4..8].copy_from_slice(b"MIMI");
    match disk {
        None => uuid[8..12].copy_from_slice(b"POOL"),
        Some(disk_id) => {
            uuid[2..4].copy_from_slice(&disk_id.to_le_bytes());
            uuid[8..12].copy_from_slice(b"DISK");
        }
    }
    uuid
}

#[cfg(test)]
mod tests {
    use {super::*, std::path::PathBuf, tempfile::TempDir};

    fn entry(id: DiskId, path: PathBuf, tier: StorageTier, media: MediaType, cap: u64) -> DiskConfigEntry {
        DiskConfigEntry { id, path, media_type: media, tier, capacity_bytes: cap }
    }

    fn small_pool(tmp: &TempDir) -> PoolConfig {
        let p0 = tmp.path().join("disk0.img");
        let p1 = tmp.path().join("disk1.img");
        PoolConfig {
            node_id: 1,
            disks: vec![
                entry(0, p0, StorageTier::Hot, MediaType::NVMe, 32 * 1024 * 1024),
                entry(1, p1, StorageTier::Cold, MediaType::Hdd, 32 * 1024 * 1024),
            ],
        }
    }

    fn state_of(status: &PoolStatus, disk_id: DiskId) -> DiskState {
        status.disks.iter().find(|disk| disk.disk_id == disk_id).unwrap().state
    }

    #[test]
    fn create_then_open_round_trip() {
        let tmp = TempDir::new().unwrap();
        let cfg = small_pool(&tmp);
        let mgr = PoolManager::create(cfg.clone()).unwrap();
        let s = mgr.status();
        assert_eq!((s.node_id, s.disk_count), (1, 2));
        drop(mgr);
        let opened = PoolManager::open(cfg).unwrap();
        let s = opened.status();
        assert_eq!(s.disk_count, 2);
        assert!(s.disks.iter().all(|disk| disk.state == DiskState::Online && disk.present));
        assert_eq!(opened.descriptors().get(1).unwrap().disk_uuid, opened.disk_superblock(1).unwrap().disk_uuid);
    }

    #[test]
    fn empty_config_rejected() {
        assert!(matches!(PoolManager::create(PoolConfig::new(1)), Err(PoolError::EmptyPool)));
    }

    #[test]
    fn duplicate_disk_id_rejected() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("dupe.img");
        let cfg = PoolConfig {
            node_id: 1,
            disks: vec![
                entry(0, p.clone(), StorageTier::Hot, MediaType::Ssd, 8 * 1024 * 1024),
                entry(0, p, StorageTier::Hot, MediaType::Ssd, 8 * 1024 * 1024),
            ],
        };
        assert!(matches!(PoolManager::create(cfg), Err(PoolError::DuplicateDiskId(0))));
    }

    #[test]
    fn a_missing_disk_is_faulted_and_reports_its_capacity_and_the_journal_disk_must_be_present() {
        let tmp = TempDir::new().unwrap();
        let cfg = small_pool(&tmp);
        drop(PoolManager::create(cfg.clone()).unwrap());
        std::fs::rename(tmp.path().join("disk1.img"), tmp.path().join("away.img")).unwrap();
        let opened = PoolManager::open(cfg.clone()).unwrap();
        let status = opened.status();
        let missing = status.disks.iter().find(|disk| disk.disk_id == 1).unwrap();
        assert_eq!((missing.state, missing.present), (DiskState::Faulted, false));
        assert_eq!(missing.capacity_bytes, 32 * 1024 * 1024);
        assert_eq!(status.faulted_disks, [1]);
        assert_eq!(opened.pick_disk(StorageTier::Cold, BucketKind::Data), None, "placement skips it");
        std::fs::rename(tmp.path().join("disk0.img"), tmp.path().join("gone.img")).unwrap();
        assert!(matches!(PoolManager::open(cfg), Err(PoolError::JournalDiskMissing(0))));
    }

    #[test]
    fn add_disk_describes_it() {
        let tmp = TempDir::new().unwrap();
        let mut mgr = PoolManager::create(small_pool(&tmp)).unwrap();
        mgr.add_disk(entry(2, tmp.path().join("disk2.img"), StorageTier::Warm, MediaType::SdEmmc, 16 * 1024 * 1024)).unwrap();
        assert_eq!(mgr.status().disk_count, 3);
        let added = mgr.descriptors().get(2).unwrap();
        assert_eq!((added.media_type, added.bucket_count), (MediaType::SdEmmc, 16));
        assert!(mgr.disk_superblock(2).is_some());
        assert!(matches!(
            mgr.add_disk(entry(2, tmp.path().join("again.img"), StorageTier::Warm, MediaType::Ssd, 16 << 20)),
            Err(PoolError::DuplicateDiskId(2))
        ));
    }

    #[test]
    fn remove_disk_marks_draining_and_placement_skips_it() {
        let tmp = TempDir::new().unwrap();
        let mut mgr = PoolManager::create(small_pool(&tmp)).unwrap();
        mgr.remove_disk(0).unwrap();
        assert_eq!(state_of(&mgr.status(), 0), DiskState::Draining);
        assert_eq!(mgr.pick_disk(StorageTier::Hot, BucketKind::Data), None);
        assert!(matches!(mgr.remove_disk(99), Err(PoolError::DiskNotFound(99))));
    }

    #[test]
    fn pick_disk_respects_tier() {
        let tmp = TempDir::new().unwrap();
        let mgr = PoolManager::create(small_pool(&tmp)).unwrap();
        assert_eq!(mgr.pick_disk(StorageTier::Hot, BucketKind::Data), Some(0));
        assert_eq!(mgr.pick_disk(StorageTier::Cold, BucketKind::Data), Some(1));
        assert_eq!(mgr.pick_disk(StorageTier::Warm, BucketKind::Data), None);
    }

    #[test]
    fn placement_rule_round_trip() {
        let tmp = TempDir::new().unwrap();
        let mut mgr = PoolManager::create(small_pool(&tmp)).unwrap();
        let rule = PlacementRule::Pin {
            query: mimisbrunnr_types::Query::has_tag(mimisbrunnr_types::TagId::new(7)),
            tier: StorageTier::Hot,
        };
        assert_eq!(mgr.add_placement_rule(rule.clone()), 1);
        assert_eq!(mgr.placement_rules().iter().collect::<Vec<_>>(), vec![(1, &rule)]);
    }

    #[test]
    fn status_tier_breakdown() {
        let tmp = TempDir::new().unwrap();
        let s = PoolManager::create(small_pool(&tmp)).unwrap().status();
        assert_eq!(s.by_tier[&StorageTier::Hot].disk_count, 1);
        assert_eq!(s.by_tier[&StorageTier::Cold].disk_count, 1);
    }

    #[test]
    fn open_with_wrong_node_id_errors() {
        let tmp = TempDir::new().unwrap();
        let cfg = small_pool(&tmp);
        let _mgr = PoolManager::create(cfg.clone()).unwrap();
        let mut bad = cfg;
        bad.node_id = 99;
        assert!(matches!(PoolManager::open(bad), Err(PoolError::NodeIdMismatch { .. })));
    }

    #[test]
    fn save_config_persists_post_add_disk() {
        let tmp = TempDir::new().unwrap();
        let mut mgr = PoolManager::create(small_pool(&tmp)).unwrap();
        mgr.add_disk(entry(2, tmp.path().join("dynamic.img"), StorageTier::Warm, MediaType::Ssd, 16 * 1024 * 1024)).unwrap();
        let toml_path = tmp.path().join("pool.toml");
        mgr.save_config(&toml_path).unwrap();
        let reloaded = PoolConfig::load_toml(&toml_path).unwrap();
        assert_eq!(reloaded.disks.len(), 3);
        assert!(reloaded.disks.iter().any(|d| d.id == 2));
    }

    #[test]
    fn a_stored_descriptor_naming_another_device_is_refused() {
        let tmp = TempDir::new().unwrap();
        let cfg = small_pool(&tmp);
        let created = PoolManager::create(cfg.clone()).unwrap();
        let mut stored = created.descriptors().clone();
        stored.get_mut(1).unwrap().disk_uuid = [9; 16];
        drop(created);
        let mut opened = PoolManager::open(cfg).unwrap();
        assert!(matches!(opened.adopt_descriptors(stored), Err(PoolError::ForeignDisk(1))));
    }
}
