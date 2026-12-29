//! Live `PoolManager` — orchestrates a multi-disk pool's lifecycle.
//!
//! Owns:
//!
//! - The pool's devices, named by the host ([`DeviceSpec`]) and recognised by the identities in
//!   their superblocks (POOL-DESIGN§1.1): nothing in the pool names a host path.
//! - Format / validate per-disk [`Superblock`]s.
//! - Every disk's [`DiskDescriptor`], persisted by the engine checkpoint in the
//!   `DiskDescriptors` tree; a disk whose device is not supplied is `Faulted` while the pool is
//!   open.
//! - The pool state record (POOL-DESIGN§1.2), persisted by the engine checkpoint in the
//!   `PoolState` tree.
//! - The placement rules, persisted by the engine checkpoint (POOL-DESIGN§1.3).
//!
//! The full placement-rule evaluator and rebalancing/drain machinery from
//! SPECIFICATION-DESIGN§8.4 are tagged as TODO for later phases — this module gives the
//! **disk-level** lifecycle (create / open / add / remove / status / pick).

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use {
    log::{trace, warn},
    mimisbrunnr_storage::{BlockDevice, BucketKind, Superblock, SuperblockIdentity},
    mimisbrunnr_types::{DiskId, DiskState, MediaType, NodeId, PlacementRule, StorageTier},
};

use crate::{
    device::DeviceSpec,
    disk::{DiskDescriptor, DiskDescriptorSet},
    error::PoolError,
    placement::PlacementRuleSet,
    state::PoolState,
};

/// Format-time defaults shared across freshly-created disks.
const FMT_BUCKET_SIZE_LOG2: u8 = 20; // 1 MiB buckets
/// Bucket 0 holds the first two superblock copies (ENGINE-DESIGN§1.1).
const FMT_FIRST_USABLE_BUCKET: u32 = 1;
/// The first disk's journal (JOURNAL-DESIGN§1.1): buckets 1–4, right after the superblock's.
// TODO(ENGINE4): the allocator places journal buckets as `Journal` buckets.
const FMT_JOURNAL_BUCKETS: [u32; 4] = [1, 2, 3, 4];
/// The journal disk's fixed index area, after the journal: the postings, forward-overflow,
/// bucket-alloc and freespace areas and the legacy blob the engine places in it.
// TODO(ENGINE4): allocated regions in place of the fixed area.
pub const INDEX_AREA_OFFSET: u64 = (FMT_JOURNAL_BUCKETS.len() as u64 + 1) << FMT_BUCKET_SIZE_LOG2; // 5 MiB
/// Length of [`INDEX_AREA_OFFSET`]'s area.
pub const INDEX_AREA_LENGTH: u64 = 32 * 1024 * 1024;
const FMT_FORMAT_VERSION: u32 = 1;

/// One disk of a pool being created or a disk being added: its device and what the pool
/// decides about it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiskSetup {
    pub device: DeviceSpec,
    /// The disk's identity, a random version-4 UUID chosen by the caller (POOL-DESIGN).
    pub disk_uuid: [u8; 16],
    pub media_type: MediaType,
    pub tier: StorageTier,
    /// Size to create or grow a whole-file device to; `None` keeps the device's size.
    pub capacity_bytes: Option<u64>,
}

/// A pool to create: its node and disks, the first holding the journal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PoolSetup {
    pub node_id: NodeId,
    /// The pool's identity, a random version-4 UUID chosen by the caller (POOL-DESIGN).
    pub fs_uuid: [u8; 16],
    pub disks: Vec<DiskSetup>,
}

/// `random` as a version-4 UUID: its version and variant bits set (RFC 9562 §5.4).
pub fn uuid_v4(mut random: [u8; 16]) -> [u8; 16] {
    random[6] = (random[6] & 0x0F) | 0x40;
    random[8] = (random[8] & 0x3F) | 0x80;
    random
}

/// Live runtime view of one present disk in the pool.
pub struct DiskRuntime {
    /// How the host named the device this time.
    pub spec: DeviceSpec,
    /// The host file [`DeviceSpec::open`] opened, or a device the embedder holds.
    pub device: Arc<dyn BlockDevice>,
    /// Cached active superblock copy, populated when the runtime is opened or freshly
    /// formatted.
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
        f.debug_struct("DiskRuntime").field("spec", &self.spec).finish_non_exhaustive()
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
    /// The device as named this time; `None` while it is absent.
    pub device: Option<DeviceSpec>,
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

impl PoolStatus {
    /// Set each disk's used bytes to `used_bytes` of its id, and the tier and pool totals to
    /// their sums.
    pub fn count_used(&mut self, used_bytes: impl Fn(DiskId) -> u64) {
        self.by_tier.values_mut().for_each(|tier| tier.used_bytes = 0);
        for disk in &mut self.disks {
            disk.used_bytes = used_bytes(disk.disk_id);
            if let Some(tier) = self.by_tier.get_mut(&disk.tier) {
                tier.used_bytes = tier.used_bytes.saturating_add(disk.used_bytes);
            }
        }
        self.total_used = self.disks.iter().map(|disk| disk.used_bytes).sum();
    }
}

/// What administrative changes alter (POOL-DESIGN§1.2), taken before one so that a failed
/// checkpoint restores it.
#[derive(Clone, Debug)]
pub struct AdministrativeState {
    descriptors: DiskDescriptorSet,
    placement_rules: PlacementRuleSet,
    state: PoolState,
    present_disks: BTreeSet<DiskId>,
}

/// Live pool orchestrator.
#[derive(Debug)]
pub struct PoolManager {
    node_id: NodeId,
    /// The pool's identity, every member's `Superblock.fs_uuid`.
    fs_uuid: [u8; 16],
    /// The disk whose superblock lists the journal's buckets.
    journal_disk: DiskId,
    /// The `Disk` id counter (ENGINE-DESIGN§1.2): the id the next added disk takes.
    next_disk_id: u64,
    /// The disks whose devices are open.
    disks: BTreeMap<DiskId, DiskRuntime>,
    /// The disks of the pool whose devices are absent: `Faulted` while the pool is open.
    missing: BTreeSet<DiskId>,
    descriptors: DiskDescriptorSet,
    placement_rules: PlacementRuleSet,
    state: PoolState,
}

impl PoolManager {
    // --------------------------------------------------------------
    // Construction
    // --------------------------------------------------------------

    /// Create a fresh pool from `setup`: format each disk's superblock with disk ids from 0 in
    /// order, the first carrying the journal, and describe each disk.
    pub fn create(setup: PoolSetup) -> Result<Self, PoolError> {
        Self::create_with(setup, |disk| Ok(Arc::new(disk.device.open(disk.capacity_bytes, false)?)))
    }

    /// [`Self::create`] on the devices `open_device` gives for each disk, such as a
    /// `MemoryDevice` the caller keeps; each disk's `device` only names it.
    pub fn create_with(
        setup: PoolSetup,
        mut open_device: impl FnMut(&DiskSetup) -> Result<Arc<dyn BlockDevice>, PoolError>,
    ) -> Result<Self, PoolError> {
        if setup.disks.is_empty() {
            return Err(PoolError::EmptyPool);
        }
        let mut mgr = Self {
            node_id: setup.node_id,
            fs_uuid: setup.fs_uuid,
            journal_disk: 0,
            next_disk_id: 0,
            disks: BTreeMap::new(),
            missing: BTreeSet::new(),
            descriptors: DiskDescriptorSet::default(),
            placement_rules: PlacementRuleSet::default(),
            state: PoolState::default(),
        };
        for disk in setup.disks {
            let journal_buckets: &[u32] = if mgr.next_disk_id == 0 { &FMT_JOURNAL_BUCKETS } else { &[] };
            let device = open_device(&disk)?;
            mgr.attach_next(disk, device, journal_buckets)?;
        }
        Ok(mgr)
    }

    /// Open the pool `devices` make up (POOL-DESIGN§1.1): every device must carry a superblock
    /// of the same pool, one of them listing the journal's buckets. Descriptors come later
    /// from the root list ([`Self::adopt_descriptors`]); until then each device is described
    /// provisionally.
    pub fn open(devices: &[DeviceSpec], read_only: bool) -> Result<Self, PoolError> {
        Self::open_with(devices, |spec| Ok(Arc::new(spec.open(None, read_only)?)))
    }

    /// [`Self::open`] on the devices `open_device` gives for each name in `devices`, such as
    /// `MemoryDevice`s the caller keeps.
    pub fn open_with(
        devices: &[DeviceSpec],
        mut open_device: impl FnMut(&DeviceSpec) -> Result<Arc<dyn BlockDevice>, PoolError>,
    ) -> Result<Self, PoolError> {
        let mut opened = Vec::with_capacity(devices.len());
        for spec in devices {
            trace!("PoolManager::open device {spec}");
            let device = open_device(spec)?;
            let superblock = Superblock::open(&device)?;
            opened.push(DiskRuntime { spec: spec.clone(), device, superblock });
        }
        let first = opened.first().ok_or(PoolError::EmptyPool)?;
        let (fs_uuid, node_id) = (first.superblock.fs_uuid, first.superblock.node_id());
        let mut disks = BTreeMap::new();
        for runtime in opened {
            if runtime.superblock.fs_uuid != fs_uuid {
                return Err(PoolError::ForeignDevice { device: runtime.spec.to_string() });
            }
            let disk_id = runtime.superblock.disk_id();
            if disks.insert(disk_id, runtime).is_some() {
                return Err(PoolError::DuplicateDiskId(disk_id));
            }
        }
        let journal_disk = disks
            .iter()
            .find(|(_, runtime)| !runtime.superblock.journal_buckets().is_empty())
            .map(|(disk_id, _)| *disk_id)
            .ok_or(PoolError::JournalDiskMissing)?;
        let mut descriptors = DiskDescriptorSet::default();
        for (disk_id, runtime) in &disks {
            // Provisional: the stored descriptor replaces it at mount.
            descriptors.insert(*disk_id, DiskDescriptor::new(runtime.superblock.disk_uuid, MediaType::Ssd, StorageTier::Warm, runtime.bucket_count()));
        }
        // Provisional: the root list's `Disk` counter replaces it at mount.
        let next_disk_id = disks.keys().next_back().map_or(0, |disk_id| u64::from(*disk_id) + 1);
        Ok(Self {
            node_id,
            fs_uuid,
            journal_disk,
            next_disk_id,
            disks,
            missing: BTreeSet::new(),
            descriptors,
            placement_rules: PlacementRuleSet::default(),
            state: PoolState::default(),
        })
    }

    /// Take the descriptors the root list's `DiskDescriptors` tree holds (POOL-DESIGN§1.1).
    /// A descriptor with no supplied device is `Faulted` while the pool is open; a supplied
    /// device without a descriptor, or whose `disk_uuid` differs from its descriptor's, is a
    /// defined error. Each present disk's `bucket_count` follows its device's capacity,
    /// refreshed at the next checkpoint.
    pub fn adopt_descriptors(&mut self, mut stored: DiskDescriptorSet) -> Result<(), PoolError> {
        for (disk_id, runtime) in &self.disks {
            let descriptor = stored.get_mut(*disk_id).ok_or_else(|| PoolError::UndescribedDevice { device: runtime.spec.to_string() })?;
            if descriptor.disk_uuid != runtime.superblock.disk_uuid {
                return Err(PoolError::ForeignDevice { device: runtime.spec.to_string() });
            }
            descriptor.bucket_count = runtime.bucket_count();
        }
        self.missing = stored.iter().map(|(disk_id, _)| disk_id).filter(|disk_id| !self.disks.contains_key(disk_id)).collect();
        for disk_id in &self.missing {
            warn!("PoolManager: disk {disk_id} has no device: Faulted");
        }
        self.descriptors = stored;
        Ok(())
    }

    /// The descriptors, placement rules, pool state and present disks, as an administrative
    /// change is about to alter them.
    pub fn administrative_state(&self) -> AdministrativeState {
        AdministrativeState {
            descriptors: self.descriptors.clone(),
            placement_rules: self.placement_rules.clone(),
            state: self.state.clone(),
            present_disks: self.disks.keys().copied().collect(),
        }
    }

    /// Undo the administrative changes made since `saved` was taken: a disk added since is
    /// dropped. The `Disk` counter keeps its value, so the id given to that disk's device is
    /// not given again.
    pub fn restore_administrative_state(&mut self, saved: AdministrativeState) {
        self.disks.retain(|disk_id, _| saved.present_disks.contains(disk_id));
        self.descriptors = saved.descriptors;
        self.placement_rules = saved.placement_rules;
        self.state = saved.state;
    }

    /// Take the root list's `Disk` id counter (ENGINE-DESIGN§1.2).
    pub fn adopt_next_disk_id(&mut self, next: u64) {
        self.next_disk_id = next;
    }

    /// The `Disk` id counter, for the root list.
    pub fn next_disk_id(&self) -> u64 {
        self.next_disk_id
    }

    /// Format `device`, which `disk.device` names, as the disk the `Disk` counter names, the
    /// journal in `journal_buckets` (empty for none), describe it and advance the counter.
    fn attach_next(&mut self, disk: DiskSetup, device: Arc<dyn BlockDevice>, journal_buckets: &[u32]) -> Result<DiskId, PoolError> {
        let disk_id = DiskId::try_from(self.next_disk_id).map_err(|_| PoolError::TooManyDisks)?;
        trace!("PoolManager format disk {disk_id} on {}", disk.device);
        let disk_uuid = disk.disk_uuid;
        Superblock::format(
            &device,
            SuperblockIdentity {
                fs_uuid: self.fs_uuid,
                disk_uuid,
                node_id: self.node_id,
                disk_id,
                bucket_size_log2: FMT_BUCKET_SIZE_LOG2,
                first_usable_bucket: FMT_FIRST_USABLE_BUCKET,
                journal_buckets,
                format_version: FMT_FORMAT_VERSION,
            },
        )?;
        let superblock = Superblock::open(&device)?;
        let runtime = DiskRuntime { spec: disk.device, device, superblock };
        self.descriptors.insert(disk_id, DiskDescriptor::new(disk_uuid, disk.media_type, disk.tier, runtime.bucket_count()));
        self.disks.insert(disk_id, runtime);
        self.next_disk_id += 1;
        Ok(disk_id)
    }

    // --------------------------------------------------------------
    // Disk lifecycle
    // --------------------------------------------------------------

    /// Add a disk to the pool: format its superblock with the id the `Disk` counter names,
    /// never reused, and describe it. The descriptor and the counter are persisted by the next
    /// checkpoint. Returns its disk id.
    pub fn add_disk(&mut self, disk: DiskSetup) -> Result<DiskId, PoolError> {
        let device = Arc::new(disk.device.open(disk.capacity_bytes, false)?);
        self.attach_next(disk, device, &[])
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

    /// The node that owns the pool.
    pub fn node_id(&self) -> NodeId {
        self.node_id
    }

    /// The disk whose superblock lists the journal's buckets.
    pub fn journal_disk(&self) -> DiskId {
        self.journal_disk
    }

    /// The disk's state while the pool is open: `Faulted` when its device is absent.
    fn live_state(&self, disk_id: DiskId, descriptor: &DiskDescriptor) -> DiskState {
        if self.missing.contains(&disk_id) { DiskState::Faulted } else { descriptor.state }
    }

    /// Snapshot of pool capacity / health, one entry per descriptor; used bytes are zero until
    /// [`PoolStatus::count_used`] counts them from the disks' alloc tables.
    pub fn status(&self) -> PoolStatus {
        let bucket_size_log2 = self.disks.get(&self.journal_disk).map_or(FMT_BUCKET_SIZE_LOG2, |runtime| runtime.superblock.bucket_size_log2);
        let mut disks = Vec::with_capacity(self.descriptors.len());
        let mut by_tier: BTreeMap<StorageTier, TierBreakdown> = BTreeMap::new();
        for (disk_id, descriptor) in self.descriptors.iter() {
            let runtime = self.disks.get(&disk_id);
            let capacity_bytes = runtime.map_or(u64::from(descriptor.bucket_count) << bucket_size_log2, |runtime| runtime.device.capacity());
            let tier_totals = by_tier.entry(descriptor.tier).or_default();
            tier_totals.disk_count += 1;
            tier_totals.capacity_bytes = tier_totals.capacity_bytes.saturating_add(capacity_bytes);
            disks.push(DiskStatus {
                disk_id,
                state: self.live_state(disk_id, descriptor),
                media_type: descriptor.media_type,
                tier: descriptor.tier,
                capacity_bytes,
                used_bytes: 0,
                device: runtime.map(|runtime| runtime.spec.clone()),
            });
        }
        PoolStatus {
            node_id: self.node_id,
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

    /// Borrow the runtime view of a present disk.
    pub fn runtime(&self, disk_id: DiskId) -> Option<&DiskRuntime> {
        self.disks.get(&disk_id)
    }

    /// The present disks in `disk_id` order.
    pub fn runtimes(&self) -> impl Iterator<Item = (DiskId, &DiskRuntime)> {
        self.disks.iter().map(|(disk_id, runtime)| (*disk_id, runtime))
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

    /// The pool state record and its persistence, written by the engine checkpoint.
    pub fn state(&self) -> &PoolState {
        &self.state
    }

    /// See [`Self::state`].
    pub fn state_mut(&mut self) -> &mut PoolState {
        &mut self.state
    }

    /// Take the record the root list's `PoolState` tree holds.
    pub fn adopt_state(&mut self, stored: PoolState) {
        self.state = stored;
    }
}

#[cfg(test)]
mod tests {
    use {super::*, tempfile::TempDir};

    /// A 32 MiB disk at `tmp`/`name`, its uuid from `seed`.
    fn disk(tmp: &TempDir, name: &str, seed: u8, tier: StorageTier, media_type: MediaType) -> DiskSetup {
        DiskSetup {
            device: DeviceSpec::whole(tmp.path().join(name)),
            disk_uuid: uuid_v4([seed; 16]),
            media_type,
            tier,
            capacity_bytes: Some(32 * 1024 * 1024),
        }
    }

    fn small_pool(tmp: &TempDir) -> PoolSetup {
        PoolSetup {
            node_id: 1,
            fs_uuid: uuid_v4([0xF0; 16]),
            disks: vec![
                disk(tmp, "disk0.img", 10, StorageTier::Hot, MediaType::NVMe),
                disk(tmp, "disk1.img", 11, StorageTier::Cold, MediaType::Hdd),
            ],
        }
    }

    #[test]
    fn uuid_v4_sets_the_version_and_variant_bits_only() {
        let uuid = uuid_v4([0xFF; 16]);
        assert_eq!((uuid[6], uuid[8]), (0x4F, 0xBF));
        assert_eq!(uuid_v4([0; 16])[6..9], [0x40, 0, 0x80]);
        assert!(uuid.iter().enumerate().all(|(index, byte)| index == 6 || index == 8 || *byte == 0xFF));
    }

    fn devices(setup: &PoolSetup) -> Vec<DeviceSpec> {
        setup.disks.iter().map(|disk| disk.device.clone()).collect()
    }

    #[test]
    fn create_then_open_in_either_order_finds_every_disk_by_its_superblock() {
        let tmp = TempDir::new().unwrap();
        let setup = small_pool(&tmp);
        let created = PoolManager::create(setup.clone()).unwrap();
        assert_eq!((created.status().node_id, created.status().disk_count), (1, 2));
        drop(created);
        let mut reversed = devices(&setup);
        reversed.reverse();
        let opened = PoolManager::open(&reversed, false).unwrap();
        assert_eq!((opened.node_id(), opened.journal_disk()), (1, 0));
        assert_eq!(opened.runtimes().map(|(disk_id, _)| disk_id).collect::<Vec<_>>(), [0, 1]);
        assert_eq!(opened.runtime(1).unwrap().spec, setup.disks[1].device);
    }

    #[test]
    fn opening_needs_the_journal_disk_and_refuses_a_device_of_another_pool_of_the_same_node() {
        let tmp = TempDir::new().unwrap();
        let setup = small_pool(&tmp);
        drop(PoolManager::create(setup.clone()).unwrap());
        assert!(matches!(PoolManager::open(&devices(&setup)[1..], false), Err(PoolError::JournalDiskMissing)));

        let other = TempDir::new().unwrap();
        let mut foreign = small_pool(&other);
        foreign.fs_uuid = uuid_v4([0xF1; 16]);
        drop(PoolManager::create(foreign.clone()).unwrap());
        let mixed = [devices(&setup)[0].clone(), foreign.disks[1].device.clone()];
        assert!(matches!(PoolManager::open(&mixed, false), Err(PoolError::ForeignDevice { .. })));
    }

    #[test]
    fn a_missing_disk_is_faulted_with_its_descriptor_capacity_and_an_undescribed_device_is_refused() {
        let tmp = TempDir::new().unwrap();
        let setup = small_pool(&tmp);
        let created = PoolManager::create(setup.clone()).unwrap();
        let stored = created.descriptors().clone();
        drop(created);
        let mut opened = PoolManager::open(&devices(&setup)[..1], false).unwrap();
        opened.adopt_descriptors(stored.clone()).unwrap();
        let status = opened.status();
        let missing = status.disks.iter().find(|disk| disk.disk_id == 1).unwrap();
        assert_eq!((missing.state, missing.device.as_ref()), (DiskState::Faulted, None));
        assert_eq!(missing.capacity_bytes, 32 * 1024 * 1024);
        assert_eq!(opened.pick_disk(StorageTier::Cold, BucketKind::Data), None);

        let mut whole = PoolManager::open(&devices(&setup), false).unwrap();
        let mut partial = stored.clone();
        let mut only_journal = DiskDescriptorSet::default();
        only_journal.insert(0, partial.get_mut(0).unwrap().clone());
        assert!(matches!(whole.adopt_descriptors(only_journal), Err(PoolError::UndescribedDevice { .. })));
        let mut renamed = stored;
        renamed.get_mut(1).unwrap().disk_uuid = [9; 16];
        assert!(matches!(whole.adopt_descriptors(renamed), Err(PoolError::ForeignDevice { .. })));
    }

    #[test]
    fn added_disks_take_the_counter_s_id_and_removed_ones_go_draining() {
        let tmp = TempDir::new().unwrap();
        let mut mgr = PoolManager::create(small_pool(&tmp)).unwrap();
        assert_eq!(mgr.next_disk_id(), 2);
        let added = mgr.add_disk(disk(&tmp, "disk2.img", 12, StorageTier::Warm, MediaType::SdEmmc)).unwrap();
        assert_eq!((added, mgr.next_disk_id()), (2, 3));
        assert_eq!(mgr.descriptors().get(2).unwrap().media_type, MediaType::SdEmmc);
        assert_eq!(mgr.runtime(2).unwrap().superblock.disk_uuid, uuid_v4([12; 16]));
        // The counter, not the highest id, names the next disk.
        mgr.adopt_next_disk_id(7);
        assert_eq!(mgr.add_disk(disk(&tmp, "disk3.img", 13, StorageTier::Warm, MediaType::Ssd)).unwrap(), 7);
        mgr.adopt_next_disk_id(u64::from(DiskId::MAX) + 1);
        assert!(matches!(mgr.add_disk(disk(&tmp, "disk4.img", 14, StorageTier::Warm, MediaType::Ssd)), Err(PoolError::TooManyDisks)));
        mgr.remove_disk(0).unwrap();
        assert_eq!(mgr.status().disks[0].state, DiskState::Draining);
        assert_eq!(mgr.pick_disk(StorageTier::Hot, BucketKind::Data), None);
        assert!(matches!(mgr.remove_disk(99), Err(PoolError::DiskNotFound(99))));
    }

    #[test]
    fn pick_disk_respects_tier_and_status_breaks_down_by_tier() {
        let tmp = TempDir::new().unwrap();
        let mgr = PoolManager::create(small_pool(&tmp)).unwrap();
        assert_eq!(mgr.pick_disk(StorageTier::Hot, BucketKind::Data), Some(0));
        assert_eq!(mgr.pick_disk(StorageTier::Cold, BucketKind::Data), Some(1));
        assert_eq!(mgr.pick_disk(StorageTier::Warm, BucketKind::Data), None);
        let status = mgr.status();
        assert_eq!(status.by_tier[&StorageTier::Hot].disk_count, 1);
        assert_eq!(status.by_tier[&StorageTier::Cold].disk_count, 1);
    }

    #[test]
    fn a_pool_inside_the_second_partition_of_an_image_opens_from_the_image_and_partition() {
        let tmp = TempDir::new().unwrap();
        let image = tmp.path().join("disk.img");
        // 128 MiB image: partition 1 is 1 MiB, partition 2 the 64 MiB after it.
        crate::device::tests::gpt_image(&image, 262_144, &[(2048, 4095), (4096, 135_167)]);
        let device: DeviceSpec = format!("{}#2", image.display()).parse().unwrap();
        let setup = PoolSetup {
            node_id: 3,
            fs_uuid: uuid_v4([0xF2; 16]),
            disks: vec![DiskSetup {
                device: device.clone(),
                disk_uuid: uuid_v4([20; 16]),
                media_type: MediaType::Ssd,
                tier: StorageTier::Hot,
                capacity_bytes: None,
            }],
        };
        drop(PoolManager::create(setup).unwrap());
        let opened = PoolManager::open(&[device], false).unwrap();
        assert_eq!(opened.node_id(), 3);
        assert_eq!(opened.runtime(0).unwrap().device.capacity(), 64 * 1024 * 1024);
    }
}
