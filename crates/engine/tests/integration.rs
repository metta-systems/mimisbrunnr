//! Integration tests for `mimisbrunnr-engine`.
//!
//! Forward-index inspection in tests goes through `assertions_of(oid)` per
//! object or the public `ForwardIndex::iter()` (added in phase R0).

use std::{ops::Bound, sync::Arc};

use mimisbrunnr_engine::{
    DiskEngine, Durability, Engine, EngineError, HybridClock, OpKind, project_op, replay_wal_op,
};

const SYNC: Durability = Durability::Sync;
use mimisbrunnr_ontology::{OntologyModule, TagDefinition, TagSemantics};
use mimisbrunnr_ontology_compiler::parse;
use mimisbrunnr_pool::{DeviceSpec, DiskSetup, PoolManager, PoolSetup};
use mimisbrunnr_storage::{BlockDevice, IdKind, MemoryDevice};
use mimisbrunnr_types::{
    Assertion, ChangeInterest, DiskState, MediaType, ObjectId, Query, StorageTier, TagId, TagOrigin, Value,
    WatchEvent,
};
use mimisbrunnr_journal::{WalOp, WalOpKind};
use mimisbrunnr_watch::Retention;
use tempfile::TempDir;

// ----------------------------------------------------------------------
// Helpers
// ----------------------------------------------------------------------

/// The index reads these tests make, read without error.
trait Reads {
    fn has(&self, tag: TagId, oid: ObjectId) -> bool;
    fn values_for(&self, key: TagId, value: &Value) -> mimisbrunnr_index::RoaringTreemap;
    fn within(&self, key: TagId, lower: Bound<&Value>, upper: Bound<&Value>) -> mimisbrunnr_index::RoaringTreemap;
    fn members_of(&self, term_id: u64) -> Option<mimisbrunnr_index::RoaringTreemap>;
    fn id_of(&self, key: TagId, value: &Value) -> Option<u64>;
    fn relation_id(&self, predicate: TagId, target: ObjectId) -> Option<u64>;
    fn rollup(&self, node: u64) -> Option<mimisbrunnr_index::Rollup>;
    fn rollup_members(&self, rollup: mimisbrunnr_index::Rollup) -> Option<mimisbrunnr_index::RoaringTreemap>;
    fn terms_total(&self) -> usize;
    fn tags_total(&self) -> usize;
}

/// The forward index and engine reads these tests make, read without error.
trait ForwardReads {
    fn tags_of(&self, oid: ObjectId) -> Vec<TagId>;
    fn entry_of(&self, oid: ObjectId) -> Option<mimisbrunnr_index::ForwardEntry>;
    fn count(&self) -> usize;
    fn slot(&self, oid: ObjectId, term_id: u64) -> Option<u64>;
}

impl ForwardReads for mimisbrunnr_index::ForwardIndex {
    fn tags_of(&self, oid: ObjectId) -> Vec<TagId> {
        self.direct_tags(oid).unwrap()
    }
    fn entry_of(&self, oid: ObjectId) -> Option<mimisbrunnr_index::ForwardEntry> {
        self.entry(oid).unwrap().map(std::borrow::Cow::into_owned)
    }
    fn count(&self) -> usize {
        self.object_count().unwrap()
    }
    fn slot(&self, oid: ObjectId, term_id: u64) -> Option<u64> {
        self.order_slot(oid, term_id).unwrap()
    }
}

trait EngineReads {
    fn assertions(&self, oid: ObjectId) -> Vec<(Assertion, TagOrigin)>;
    fn record(&self, oid: ObjectId) -> Option<mimisbrunnr_meta::ObjectRecord>;
    fn object_total(&self) -> usize;
}

impl EngineReads for Engine {
    fn assertions(&self, oid: ObjectId) -> Vec<(Assertion, TagOrigin)> {
        self.assertions_of(oid).unwrap()
    }
    fn record(&self, oid: ObjectId) -> Option<mimisbrunnr_meta::ObjectRecord> {
        self.object_table.get(oid.to_u64()).unwrap()
    }
    fn object_total(&self) -> usize {
        self.object_count().unwrap()
    }
}

impl Reads for mimisbrunnr_index::TermIndex {
    fn has(&self, tag: TagId, oid: ObjectId) -> bool {
        self.tag_contains(tag, oid).unwrap()
    }
    fn values_for(&self, key: TagId, value: &Value) -> mimisbrunnr_index::RoaringTreemap {
        self.lookup(key, value).unwrap()
    }
    fn within(&self, key: TagId, lower: Bound<&Value>, upper: Bound<&Value>) -> mimisbrunnr_index::RoaringTreemap {
        self.range(key, lower, upper).unwrap()
    }
    fn members_of(&self, term_id: u64) -> Option<mimisbrunnr_index::RoaringTreemap> {
        self.term_objects(term_id).unwrap().map(std::borrow::Cow::into_owned)
    }
    fn id_of(&self, key: TagId, value: &Value) -> Option<u64> {
        self.term_id_of(key, value).unwrap()
    }
    fn relation_id(&self, predicate: TagId, target: ObjectId) -> Option<u64> {
        self.relation_term_id(predicate, target).unwrap()
    }
    fn rollup(&self, node: u64) -> Option<mimisbrunnr_index::Rollup> {
        self.rollup_of(node).unwrap()
    }
    fn rollup_members(&self, rollup: mimisbrunnr_index::Rollup) -> Option<mimisbrunnr_index::RoaringTreemap> {
        self.rollup_objects(&rollup).unwrap().map(std::borrow::Cow::into_owned)
    }
    fn terms_total(&self) -> usize {
        self.term_count().unwrap()
    }
    fn tags_total(&self) -> usize {
        self.tag_count().unwrap()
    }
}

fn label(name: &str) -> TagDefinition {
    TagDefinition {
        id: TagId::new(0),
        name: name.into(),
        semantics: TagSemantics::Label,
        collection: Default::default(),
        key_options: Default::default(),
        implies: vec![],
        storage: None,
    }
}

/// Install a module `relations-<name>` declaring predicate `name`; returns its id.
fn predicate(engine: &mut Engine, name: &str) -> TagId {
    let source = format!(
        "[module]\nid = \"relations-{name}\"\nversion = \"1.0.0\"\nname = \"relations\"\n\n[[tags]]\nname = \"{name}\"\nkind = \"predicate\"\n"
    );
    engine.install_ontology_module(parse(&source).unwrap()).unwrap();
    engine.resolve_tag_name(name).unwrap()
}

/// A one-disk pool on `disk0.img`, and the devices that open it.
fn small_pool(tmp: &TempDir) -> (PoolSetup, Vec<DeviceSpec>) {
    small_pool_at(DeviceSpec::whole(tmp.path().join("disk0.img")))
}

fn small_pool_at(device: DeviceSpec) -> (PoolSetup, Vec<DeviceSpec>) {
    let cfg = PoolSetup {
        node_id: 1,
        fs_uuid: mimisbrunnr_pool::uuid_v4([0xF0; 16]),
        disks: vec![DiskSetup {
            device: device.clone(),
            disk_uuid: mimisbrunnr_pool::uuid_v4([0; 16]),
            media_type: MediaType::NVMe,
            tier: StorageTier::Hot,
            capacity_bytes: Some(32 * 1024 * 1024),
        }],
    };
    (cfg, vec![device])
}

/// `small_pool`'s disk as a `MemoryDevice` the test keeps: its `sync` costs nothing and it
/// outlives every engine opened on it.
fn small_memory_pool() -> (PoolSetup, Arc<dyn BlockDevice>) {
    let (mut setup, _) = small_pool_at(DeviceSpec::whole("memory0"));
    let capacity = setup.disks[0].capacity_bytes.take().unwrap();
    (setup, Arc::new(MemoryDevice::new(capacity)))
}

fn create_on_memory(setup: PoolSetup, device: &Arc<dyn BlockDevice>) -> DiskEngine {
    DiskEngine::create_on(PoolManager::create_with(setup, |_| Ok(device.clone())).unwrap()).unwrap()
}

fn open_on_memory(device: &Arc<dyn BlockDevice>) -> DiskEngine {
    DiskEngine::open_on(PoolManager::open_with(&[DeviceSpec::whole("memory0")], |_| Ok(device.clone())).unwrap()).unwrap()
}

/// A device killed after its next `writes_left` writes: every later write and sync fails, and
/// what reached `device` before stays, as after a process killed at that write.
struct KilledDevice {
    device: Arc<dyn BlockDevice>,
    writes_left: std::sync::atomic::AtomicUsize,
}

impl KilledDevice {
    fn killed() -> mimisbrunnr_storage::StorageError {
        std::io::Error::other("killed").into()
    }

    fn is_killed(&self) -> bool {
        self.writes_left.load(std::sync::atomic::Ordering::SeqCst) == 0
    }
}

impl BlockDevice for KilledDevice {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), mimisbrunnr_storage::StorageError> {
        self.device.read_at(offset, buf)
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<(), mimisbrunnr_storage::StorageError> {
        use std::sync::atomic::Ordering::SeqCst;
        self.writes_left.try_update(SeqCst, SeqCst, |left| left.checked_sub(1)).map_err(|_| Self::killed())?;
        self.device.write_at(offset, buf)
    }

    fn capacity(&self) -> u64 {
        self.device.capacity()
    }

    fn sync(&self) -> Result<(), mimisbrunnr_storage::StorageError> {
        if self.is_killed() { Err(Self::killed()) } else { self.device.sync() }
    }
}

/// A pool on a `KilledDevice` over a `MemoryDevice`: three objects, the second tagged `seen`,
/// and one placement rule, all committed.
fn killable_pool() -> (DiskEngine, Arc<KilledDevice>, Arc<dyn BlockDevice>, Vec<ObjectId>) {
    use mimisbrunnr_types::PlacementRule;
    let (setup, memory) = small_memory_pool();
    let device = Arc::new(KilledDevice { device: memory.clone(), writes_left: usize::MAX.into() });
    let mut de = create_on_memory(setup, &(device.clone() as Arc<dyn BlockDevice>));
    let seen = de.engine.register_tag("seen");
    let objects: Vec<ObjectId> = (0..3).map(|_| de.create_object(SYNC).unwrap()).collect();
    de.add_tag(objects[1], seen, SYNC).unwrap();
    de.add_placement_rule(PlacementRule::Pin { query: Query::has_tag(seen), tier: StorageTier::Cold }).unwrap();
    (de, device, memory, objects)
}

/// What the kill tests compare: the objects' tags, the placement rules, the disks, the pool
/// state record and the engine's copies of it.
fn pool_contents(de: &DiskEngine, objects: &[ObjectId]) -> impl PartialEq + std::fmt::Debug + use<> {
    let seen = de.engine.resolve_tag_name("seen").unwrap();
    let tagged: Vec<bool> = objects.iter().map(|&oid| de.engine.terms.has(seen, oid)).collect();
    let rules: Vec<_> = de.pool.placement_rules().iter().map(|(id, rule)| (id, rule.clone())).collect();
    // Sizes mean nothing while chunking is off: a new engine and the record's default differ there.
    let chunking = de.engine.default_chunking;
    let chunking = (chunking.algo != mimisbrunnr_types::ChunkingAlgo::None).then_some(chunking);
    let engine_copies = (chunking, de.engine.default_chunking_threshold, de.engine.terms.rollup_threshold());
    (de.engine.object_total(), tagged, rules, de.pool.status().disks, de.pool.state().record.clone(), engine_copies)
}

/// The primary disk's bucket alloc table.
fn primary_alloc(de: &DiskEngine) -> &mimisbrunnr_storage::BucketAllocTable {
    &de.engine.bucket_alloc[&de.superblock.disk_id]
}

/// Every region the committed root and the disk descriptors name is in a `Node` bucket its
/// disk's alloc table holds at the generation the pointer carries.
fn assert_alloc_tables_hold_every_committed_region(de: &DiskEngine, context: &str) {
    let tables = de.pool.descriptors().iter().filter_map(|(_, descriptor)| descriptor.buckets_root.clone());
    for copy in de.committed_root().entries().iter().map(|entry| entry.root.clone()).chain(tables).flat_map(|root| root.copies().to_vec()) {
        let entry = de.engine.bucket_alloc.get(&copy.disk_id).and_then(|table| table.get(copy.bucket_no));
        let entry = entry.unwrap_or_else(|| panic!("{context}: bucket {} of disk {} is in its table", copy.bucket_no, copy.disk_id));
        assert_eq!(entry.kind().unwrap(), mimisbrunnr_storage::BucketKind::Node, "{context}");
        assert_eq!(entry.generation, copy.generation, "{context}");
    }
}

fn install_car_vehicle(engine: &mut Engine) -> (TagId, TagId) {
    let module = OntologyModule {
        id: "core".into(),
        version: "0.1".into(),
        name: "core".into(),
        tags: vec![label("vehicle"), label("car")],
        implications: vec![("car".into(), "vehicle".into())],
        relations: vec![],
        value_rules: vec![],
    };
    engine.install_ontology_module(module).unwrap();
    let car = engine.resolve_tag_name("car").unwrap();
    let vehicle = engine.resolve_tag_name("vehicle").unwrap();
    (car, vehicle)
}

// ----------------------------------------------------------------------
// In-memory Engine
// ----------------------------------------------------------------------

#[test]
fn ensure_oid_exists_is_idempotent_and_advances_counter() {
    let mut e = Engine::new(1);
    let pinned = ObjectId::from_parts(1, 100);
    e.ensure_oid_exists(pinned).unwrap();
    assert!(e.record(pinned).is_some());

    // Repeat call: still ok, no duplicate insert.
    e.ensure_oid_exists(pinned).unwrap();
    assert_eq!(e.object_total(), 1);

    // The next freshly-created oid must skip past the pinned local seq.
    let fresh = e.create_object().unwrap();
    assert!(fresh.local_seq() > pinned.local_seq());
}

#[test]
fn create_object_increments_local_seq_and_yields_unique_oids() {
    let mut e = Engine::new(7);
    let a = e.create_object().unwrap();
    let b = e.create_object().unwrap();
    let c = e.create_object().unwrap();
    assert_ne!(a, b);
    assert_ne!(b, c);
    assert_eq!(a.node_id(), 7);
    assert_eq!(b.local_seq(), a.local_seq() + 1);
    assert_eq!(c.local_seq(), b.local_seq() + 1);
    assert_eq!(e.object_total(), 3);
}

#[test]
fn add_tag_materialises_ontology_implications() {
    let mut e = Engine::new(1);
    let (car, vehicle) = install_car_vehicle(&mut e);
    let oid = e.create_object().unwrap();
    e.add_tag(oid, car).unwrap();
    let asserts = e.assertions(oid).to_vec();

    // Both `car` (Direct) and `vehicle` (Materialized) appear.
    let direct: Vec<_> = asserts
        .iter()
        .filter(|(_, o)| *o == TagOrigin::Direct)
        .filter_map(|(a, _)| match a {
            Assertion::Tag(t) => Some(*t),
            _ => None,
        })
        .collect();
    let materialised: Vec<_> = asserts
        .iter()
        .filter(|(_, o)| *o == TagOrigin::Materialized)
        .filter_map(|(a, _)| match a {
            Assertion::Tag(t) => Some(*t),
            _ => None,
        })
        .collect();
    assert_eq!(direct, vec![car]);
    assert_eq!(materialised, vec![vehicle]);
    // Both tag bitmaps now contain the object.
    assert!(e.terms.has(car, oid));
    assert!(e.terms.has(vehicle, oid));
}

#[test]
fn remove_tag_reverses_materialisation_when_unique_source() {
    let mut e = Engine::new(1);
    let (car, vehicle) = install_car_vehicle(&mut e);
    let oid = e.create_object().unwrap();
    e.add_tag(oid, car).unwrap();
    assert!(e.terms.has(vehicle, oid));
    e.remove_tag(oid, car).unwrap();
    let asserts = e.assertions(oid).to_vec();
    assert!(asserts.is_empty(), "expected empty assertions, got {asserts:?}");
    assert!(!e.terms.has(car, oid));
    assert!(!e.terms.has(vehicle, oid));
}

#[test]
fn remove_tag_keeps_materialised_when_another_direct_implies_it() {
    let mut e = Engine::new(1);
    // car → vehicle, truck → vehicle. tag both; remove car; vehicle stays.
    let module = OntologyModule {
        id: "vehicles".into(),
        version: "0.1".into(),
        name: "vehicles".into(),
        tags: vec![label("vehicle"), label("car"), label("truck")],
        implications: vec![("car".into(), "vehicle".into()), ("truck".into(), "vehicle".into())],
        relations: vec![],
        value_rules: vec![],
    };
    e.install_ontology_module(module).unwrap();
    let car = e.resolve_tag_name("car").unwrap();
    let truck = e.resolve_tag_name("truck").unwrap();
    let vehicle = e.resolve_tag_name("vehicle").unwrap();

    let oid = e.create_object().unwrap();
    e.add_tag(oid, car).unwrap();
    e.add_tag(oid, truck).unwrap();
    assert!(e.terms.has(vehicle, oid));
    let mut direct = vec![car, truck];
    direct.sort();
    assert_eq!(e.forward_index.tags_of(oid), direct, "implied tags are not stored");
    e.remove_tag(oid, car).unwrap();
    // truck still implies vehicle.
    assert!(e.terms.has(vehicle, oid));
    assert!(e.terms.has(truck, oid));
    assert!(!e.terms.has(car, oid));
    // Removing a tag the object has only by implication changes nothing.
    e.remove_tag(oid, vehicle).unwrap();
    assert!(e.terms.has(vehicle, oid));
}

#[test]
fn deleting_an_object_removes_it_from_exactly_the_postings_of_its_closure() {
    let mut e = Engine::new(1);
    let (car, vehicle) = install_car_vehicle(&mut e);
    let year = e.register_tag("year");
    let made_by = predicate(&mut e, "made_by");
    let doomed = e.create_object().unwrap();
    let other = e.create_object().unwrap();
    let maker = e.create_object().unwrap();
    e.add_tag(doomed, car).unwrap();
    e.set_attr(doomed, year, Value::Int(2020)).unwrap();
    e.add_relation(doomed, made_by, maker).unwrap();
    e.add_tag(other, vehicle).unwrap();
    e.set_attr(other, year, Value::Int(2020)).unwrap();
    let relation = e.terms.relation_id(made_by, maker).unwrap();
    assert!(e.terms.members_of(relation).unwrap().contains(doomed.to_u64()));

    e.delete_object(doomed).unwrap();
    assert!(!e.terms.has(car, doomed));
    assert!(!e.terms.has(vehicle, doomed));
    assert_eq!(e.terms.values_for(year, &Value::Int(2020)).iter().collect::<Vec<_>>(), [other.to_u64()]);
    assert!(e.terms.members_of(relation).unwrap().is_empty());
    assert!(e.terms.has(vehicle, other), "other objects keep their postings");
    assert!(e.forward_index.entry_of(doomed).is_none());
}

#[test]
fn implied_postings_and_direct_forward_entries_survive_reopen_and_replay() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);
    let mut de = DiskEngine::create(cfg).unwrap();
    let (car, vehicle) = install_car_vehicle(&mut de.engine);
    let made_by = predicate(&mut de.engine, "made_by");
    let committed = de.create_object(SYNC).unwrap();
    let maker = de.create_object(SYNC).unwrap();
    de.add_tag(committed, car, SYNC).unwrap();
    de.add_relation(committed, made_by, maker, SYNC).unwrap();
    de.checkpoint().unwrap();
    let journaled = de.create_object(SYNC).unwrap();
    de.add_tag(journaled, car, SYNC).unwrap();
    drop(de);

    let de = DiskEngine::open(&cfg_path).unwrap();
    for oid in [committed, journaled] {
        assert!(de.engine.terms.has(vehicle, oid), "{oid:?} implied by car");
        assert_eq!(de.engine.forward_index.tags_of(oid), [car]);
    }
    let relation = de.engine.terms.relation_id(made_by, maker).unwrap();
    assert!(de.engine.forward_index.entry_of(committed).unwrap().terms.contains(&relation));
    assert_eq!(de.engine.query(&Query::Related { predicate: made_by, target: maker }).unwrap().len(), 1);
}

#[test]
fn set_attr_round_trips_through_the_term_dictionary() {
    let mut e = Engine::new(1);
    let oid = e.create_object().unwrap();
    let key = e.register_tag("year");
    e.set_attr(oid, key, Value::Int(2024)).unwrap();
    let bm = e.terms.values_for(key, &Value::Int(2024));
    assert_eq!(bm.len(), 1);
    let scan = e
        .terms
        .within(key, Bound::Included(&Value::Int(2020)), Bound::Excluded(&Value::Int(2025)));
    assert_eq!(scan.len(), 1);
}

#[test]
fn remove_attr_by_term_scrubs_indices() {
    let mut e = Engine::new(1);
    let oid = e.create_object().unwrap();
    let key = e.register_tag("name");
    let v = Value::Text("Aphex".into());
    e.set_attr(oid, key, v.clone()).unwrap();
    let term_id = e.terms.id_of(key, &v).unwrap();
    e.remove_attr(oid, term_id).unwrap();
    assert_eq!(e.terms.values_for(key, &v).len(), 0);
    assert!(e.assertions(oid).is_empty());
}

#[test]
fn query_has_tag_returns_correct_bitmap() {
    let mut e = Engine::new(1);
    let tag = e.register_tag("blue");
    let oids: Vec<_> = (0..5).map(|_| e.create_object().unwrap()).collect();
    for o in &oids {
        e.add_tag(*o, tag).unwrap();
    }
    let bm = e.query(&Query::has_tag(tag)).unwrap();
    assert_eq!(bm.len(), 5);
}

#[test]
fn query_isa_matches_descendant_tags() {
    let mut e = Engine::new(1);
    let (car, vehicle) = install_car_vehicle(&mut e);
    let o1 = e.create_object().unwrap();
    let o2 = e.create_object().unwrap();
    e.add_tag(o1, car).unwrap();
    // Direct `vehicle` tag.
    e.add_tag(o2, vehicle).unwrap();
    let bm = e.query(&Query::has_tag(vehicle)).unwrap();
    assert_eq!(bm.len(), 2);
}

#[test]
fn delete_object_tombstones_and_strips_indices() {
    let mut e = Engine::new(1);
    let oid = e.create_object().unwrap();
    let tag = e.register_tag("doomed");
    e.add_tag(oid, tag).unwrap();
    assert!(e.terms.has(tag, oid));
    e.delete_object(oid).unwrap();
    assert!(!e.terms.has(tag, oid));
    let bm = e.query(&Query::has_tag(tag)).unwrap();
    assert!(bm.is_empty());
    assert_eq!(e.object_total(), 1); // tombstone keeps the slot
}

#[test]
fn subscribe_then_add_tag_drains_entered_event() {
    let mut e = Engine::new(1);
    let tag = e.register_tag("watched");
    let id = e
        .subscribe(
            "ws".into(),
            Query::has_tag(tag),
            ChangeInterest::ALL,
            Retention::default(),
        )
        .unwrap();
    let oid = e.create_object().unwrap();
    e.add_tag(oid, tag).unwrap();
    let events = e.subscriptions.drain(id);
    assert!(events.iter().any(|ev| matches!(ev, WatchEvent::Entered { .. })));
}

#[test]
fn far_ids_from_two_nodes_appear_in_a_query_a_facet_and_a_subscription() {
    let mut e = Engine::new(1);
    let photo = e.register_tag("photo");
    let travel = e.register_tag("travel");
    let far: Vec<ObjectId> =
        [ObjectId::from_parts(0, (1 << 32) + 5), ObjectId::from_parts(3, 7), ObjectId::from_parts(3, (1 << 40) + 1)].into();
    // Ids equal in their low 32 bits must stay apart.
    let alias = ObjectId::from_parts(0, 5);
    for oid in far.iter().chain([&alias]) {
        e.ensure_oid_exists(*oid).unwrap();
        e.add_tag(*oid, photo).unwrap();
    }
    e.add_tag(far[0], travel).unwrap();
    e.add_tag(far[2], travel).unwrap();

    let both = e.query_full(&Query::And(vec![Query::has_tag(photo), Query::has_tag(travel)])).unwrap();
    assert_eq!(both, [far[0], far[2]]);

    let executor = mimisbrunnr_query::QueryExecutor::new(&e.terms, &e.forward_index, &e.ontology);
    let facets = mimisbrunnr_query::FacetedExplorer::new(&executor).explore(&Query::has_tag(travel), 10).unwrap();
    let photo_facet = facets.iter().find(|facet| facet.tag == photo).unwrap();
    assert_eq!(photo_facet.count, 2);

    let id = e.subscribe("far".into(), Query::has_tag(travel), ChangeInterest::ALL, Retention::default()).unwrap();
    e.add_tag(far[1], travel).unwrap();
    let members = &e.subscriptions.subscriptions[&id].cached_result;
    assert_eq!(members.iter().collect::<Vec<_>>(), far.iter().map(|oid| oid.to_u64()).collect::<Vec<_>>());
    assert!(!members.contains(alias.to_u64()));
}

#[test]
fn add_relation_records_forward_assertion() {
    let mut e = Engine::new(1);
    let pred = predicate(&mut e, "links");
    let src = e.create_object().unwrap();
    let dst = e.create_object().unwrap();
    e.add_relation(src, pred, dst).unwrap();
    let asserts = e.assertions(src).to_vec();
    assert!(asserts.iter().any(|(a, _)| matches!(
        a,
        Assertion::Relation { predicate: p, target: t } if *p == pred && *t == dst
    )));
}

#[test]
fn remove_relation_drops_assertion() {
    let mut e = Engine::new(1);
    let pred = predicate(&mut e, "links");
    let src = e.create_object().unwrap();
    let dst = e.create_object().unwrap();
    e.add_relation(src, pred, dst).unwrap();
    e.remove_relation(src, pred, dst).unwrap();
    let asserts = e.assertions(src).to_vec();
    assert!(!asserts.iter().any(|(a, _)| matches!(a, Assertion::Relation { .. })));
}

#[test]
fn delete_unknown_object_errors() {
    let mut e = Engine::new(1);
    let ghost = ObjectId::from_parts(1, 999);
    assert!(matches!(
        e.delete_object(ghost),
        Err(EngineError::ObjectNotFound(_))
    ));
}

#[test]
fn add_tag_unknown_object_errors() {
    let mut e = Engine::new(1);
    let ghost = ObjectId::from_parts(1, 999);
    let tag = e.register_tag("x");
    assert!(matches!(
        e.add_tag(ghost, tag),
        Err(EngineError::ObjectNotFound(_))
    ));
}

#[test]
fn install_ontology_module_advances_tag_id() {
    let mut e = Engine::new(1);
    install_car_vehicle(&mut e);
    let extra = e.register_tag("brand_new");
    // car=1, vehicle=2 (or vice versa); register_tag picks whichever is next.
    assert!(extra.raw() >= 3);
}

// ----------------------------------------------------------------------
// Clock
// ----------------------------------------------------------------------

#[test]
fn hybrid_clock_now_is_monotonic() {
    let mut clk = HybridClock::new(1);
    let mut prev = clk.now();
    for _ in 0..500 {
        let next = clk.now();
        assert!(next >= prev);
        prev = next;
    }
}

// ----------------------------------------------------------------------
// WAL projection round-trip
// ----------------------------------------------------------------------

#[test]
fn wal_projection_round_trip_add_tag() {
    let mut e = Engine::new(1);
    let (car, vehicle) = install_car_vehicle(&mut e);
    let oid = e.create_object().unwrap();
    let op = OpKind::AddTag { oid, tag: car };
    let wal_op = project_op(&op, 0);
    let (kind, payload) = wal_op.encode().unwrap();
    assert_eq!(kind, WalOpKind::AddTag);

    // Decode and verify variant.
    let decoded = WalOp::decode(kind, &payload).unwrap();
    assert!(matches!(decoded, WalOp::AddTag(_)));

    // Replay against a fresh engine. The replay needs the ontology to do
    // the same materialisation, so we install it on the fresh engine first.
    let mut fresh = Engine::new(1);
    install_car_vehicle(&mut fresh);
    // Replay a CreateObject so the oid exists.
    let create_op = project_op(&OpKind::CreateObject { oid }, 0);
    let (cknd, cpl) = create_op.encode().unwrap();
    replay_wal_op(&mut fresh, cknd, &cpl, 1, 0).unwrap();
    replay_wal_op(&mut fresh, kind, &payload, 2, 0).unwrap();

    assert!(fresh.terms.has(car, oid));
    assert!(fresh.terms.has(vehicle, oid));
}

#[test]
fn wal_replay_idempotent_under_lsn() {
    let mut e = Engine::new(1);
    let oid = ObjectId::from_parts(1, 42);
    let op = OpKind::CreateObject { oid };
    let wal_op = project_op(&op, 0);
    let (kind, payload) = wal_op.encode().unwrap();
    replay_wal_op(&mut e, kind, &payload, 1, 0).unwrap();
    let snapshot_count = e.object_total();

    // Re-applying the same LSN must error and not change state.
    let err = replay_wal_op(&mut e, kind, &payload, 1, 0).unwrap_err();
    assert!(matches!(err, EngineError::LsnAlreadyApplied(1)));
    assert_eq!(e.object_total(), snapshot_count);
}

// ----------------------------------------------------------------------
// DiskEngine round-trip
// ----------------------------------------------------------------------

#[test]
fn disk_engine_create_open_round_trip_preserves_tag() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);

    let mut de = DiskEngine::create(cfg).unwrap();
    let tag = de.engine.register_tag("persistent");
    let oid = de.create_object(SYNC).unwrap();
    de.add_tag(oid, tag, SYNC).unwrap();
    de.checkpoint().unwrap();
    drop(de);

    let de2 = DiskEngine::open(&cfg_path).unwrap();
    let tag2 = de2.engine.resolve_tag_name("persistent").unwrap();
    assert_eq!(tag2, tag);
    let bm = de2.engine.query(&Query::has_tag(tag2)).unwrap();
    assert_eq!(bm.len(), 1);
}

#[test]
fn one_change_to_populated_trees_appends_one_run_each_and_pins_hold_until_commit() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);
    let buffered = Durability::Buffered { max_delay: std::time::Duration::from_secs(60) };
    let mut de = DiskEngine::create(cfg).unwrap();
    let bulk = de.engine.register_tag("bulk");
    let year = de.engine.register_tag("year");
    let mut objects = Vec::new();
    for index in 0..200i64 {
        let oid = de.create_object(buffered).unwrap();
        de.add_tag(oid, bulk, buffered).unwrap();
        de.set_attr(oid, year, Value::Int(2000 + index % 20), buffered).unwrap();
        objects.push(oid);
    }
    assert!(de.engine.journal_pins().iter().any(|pin| pin.is_active()), "unflushed changes pin the journal");
    de.checkpoint().unwrap();
    assert!(de.engine.journal_pins().iter().all(|pin| !pin.is_active()), "a commit clears every pin");
    drop(de);

    let mut de = DiskEngine::open(&cfg_path).unwrap();
    let runs = |de: &DiskEngine| (de.engine.terms.dictionary_run_count(), de.engine.forward_index.run_count());
    let before = runs(&de);
    let (Some(dictionary_runs), Some(forward_runs)) = before else { panic!("trees read at mount: {before:?}") };
    for _ in 0..100 {
        assert_eq!(de.engine.query(&Query::has_tag(bulk)).unwrap().len(), 200);
    }
    de.checkpoint().unwrap();
    assert_eq!(runs(&de), before, "lookups and an empty commit write no run");
    let extra = de.engine.register_tag("extra");
    de.add_tag(objects[7], extra, buffered).unwrap();
    de.checkpoint().unwrap();
    assert_eq!(runs(&de), (Some(dictionary_runs + 1), Some(forward_runs + 1)));
    drop(de);

    let de = DiskEngine::open(&cfg_path).unwrap();
    assert_eq!(de.engine.query(&Query::has_tag(extra)).unwrap().iter().collect::<Vec<_>>(), [objects[7].to_u64()]);
    assert_eq!(de.engine.query(&Query::has_tag(bulk)).unwrap().len(), 200);
    assert_eq!(de.engine.terms.values_for(year, &Value::Int(2007)).len(), 10);
}

#[test]
fn tag_ids_never_reused_after_reopen() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);

    let mut de = DiskEngine::create(cfg).unwrap();
    let (car, vehicle) = install_car_vehicle(&mut de.engine);
    de.checkpoint().unwrap();
    drop(de);

    let mut de = DiskEngine::open(&cfg_path).unwrap();
    let adhoc = de.engine.register_tag("adhoc");
    assert_ne!(adhoc, car);
    assert_ne!(adhoc, vehicle);
    de.engine
        .install_ontology_module(OntologyModule {
            id: "extra".into(),
            version: "0.1".into(),
            name: "extra".into(),
            tags: vec![label("boat")],
            implications: vec![],
            relations: vec![],
            value_rules: vec![],
        })
        .unwrap();
    let boat = de.engine.resolve_tag_name("boat").unwrap();
    assert!(![car, vehicle, adhoc].contains(&boat));
    // Earlier names still resolve to their original ids.
    assert_eq!(de.engine.resolve_tag_name("car"), Some(car));
    assert_eq!(de.engine.resolve_tag_name("vehicle"), Some(vehicle));
}

#[test]
fn ids_of_removed_tags_rules_subscriptions_and_placement_rules_are_never_reused_after_reopen_or_crash() {
    use {mimisbrunnr_ontology::ScrubPolicy, mimisbrunnr_storage::IdKind};
    let module =|id: &str| OntologyModule {
        id: id.into(),
        version: "0.1".into(),
        name: id.into(),
        tags: vec![label(&format!("{id}-a")), label(&format!("{id}-b"))],
        implications: vec![(format!("{id}-a"), format!("{id}-b").into())],
        relations: vec![],
        value_rules: vec![],
    };
    let (setup, device) = small_memory_pool();
    let mut de = create_on_memory(setup, &device);
    let red = de.engine.register_tag("red");
    let watch = |de: &mut DiskEngine| {
        de.subscribe("red".into(), Query::has_tag(red), ChangeInterest::ALL, Retention::default()).unwrap()
    };
    let pin = || mimisbrunnr_types::PlacementRule::Pin { query: Query::has_tag(red), tier: mimisbrunnr_types::StorageTier::Cold };
    let next_rule = |de: &DiskEngine| de.engine.ontology.next_rule_id;

    // Allocated, removed and checkpointed: the trees hold none of them.
    de.install_ontology_module(module("first"), SYNC).unwrap();
    let (tag, rule) = (de.engine.resolve_tag_name("first-b").unwrap(), next_rule(&de) - 1);
    let subscription = watch(&mut de);
    let placement = de.add_placement_rule(pin()).unwrap();
    de.remove_ontology_module("first", ScrubPolicy::RemoveUnique, SYNC).unwrap();
    de.engine.subscriptions.unregister(subscription).unwrap();
    de.remove_placement_rule(placement).unwrap();
    drop(de);

    let mut de = open_on_memory(&device);
    assert_eq!(de.committed_root().id_counter(IdKind::Tag), u64::from(tag.raw()) + 1);
    assert!(next_rule(&de) > rule);
    assert!(watch(&mut de) > subscription);
    assert!(de.add_placement_rule(pin()).unwrap() > placement);

    // Allocated and removed after the checkpoint, then a crash: replay passes their ids.
    de.install_ontology_module(module("second"), SYNC).unwrap();
    let (tag, rule) = (de.engine.resolve_tag_name("second-b").unwrap(), next_rule(&de) - 1);
    de.remove_ontology_module("second", ScrubPolicy::RemoveUnique, SYNC).unwrap();
    drop(de);
    let mut de = open_on_memory(&device);
    assert!(de.committed_root().id_counter(IdKind::Tag) <= u64::from(tag.raw()), "the crash lost no checkpoint");
    assert!(next_rule(&de) > rule);
    assert!(de.engine.register_tag("later") > tag);

    // Another node's objects leave this node's object ids alone.
    let next = de.engine.next_oid_local();
    de.engine.ensure_oid_exists(ObjectId::from_parts(de.engine.node_id + 1, 500)).unwrap();
    assert_eq!(de.create_object(SYNC).unwrap(), ObjectId::from_parts(de.engine.node_id, next));
}

#[test]
fn a_crash_after_an_install_and_before_the_checkpoint_replays_records_and_postings() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);

    let mut de = DiskEngine::create(cfg).unwrap();
    de.checkpoint().unwrap();
    de.install_ontology_module(OntologyModule {
        id: "core".into(),
        version: "0.1".into(),
        name: "core".into(),
        tags: vec![label("vehicle"), label("car")],
        implications: vec![("car".into(), "vehicle".into())],
        relations: vec![],
        value_rules: vec![],
    }, SYNC)
    .unwrap();
    let (car, vehicle) = (de.engine.resolve_tag_name("car").unwrap(), de.engine.resolve_tag_name("vehicle").unwrap());
    let adhoc = de.engine.register_tag("adhoc");
    let oid = de.create_object(SYNC).unwrap();
    de.add_tag(oid, car, SYNC).unwrap();
    de.add_tag(oid, adhoc, SYNC).unwrap();
    let uids = de.engine.ontology.uids.clone();
    drop(de); // no commit: the ontology exists only in the journal

    let de = DiskEngine::open(&cfg_path).unwrap();
    assert_eq!(de.engine.resolve_tag_name("car"), Some(car));
    assert_eq!(de.engine.resolve_tag_name("vehicle"), Some(vehicle));
    assert_eq!(de.engine.resolve_tag_name("adhoc"), Some(adhoc));
    assert_eq!(de.engine.ontology.uids, uids);
    assert!(de.engine.ontology.installed_modules.contains_key("core"));
    // The derived posting replays because the rule was there first.
    assert!(de.engine.terms.has(car, oid));
    assert!(de.engine.terms.has(vehicle, oid));
    assert!(de.engine.terms.has(adhoc, oid));
}

#[test]
fn placement_rules_commit_with_a_checkpoint_and_survive_reopen() {
    use mimisbrunnr_types::{PlacementRule, Query, StorageTier};
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);

    let mut de = DiskEngine::create(cfg).unwrap();
    let (car, vehicle) = install_car_vehicle(&mut de.engine);
    let pin = PlacementRule::Pin { query: Query::has_tag(car), tier: StorageTier::Cold };
    let colocate = PlacementRule::Colocate { query: Query::Not(Box::new(Query::has_tag(vehicle))) };
    let pin_id = de.add_placement_rule(pin.clone()).unwrap();
    let colocate_id = de.add_placement_rule(colocate.clone()).unwrap();
    drop(de); // each add committed its own checkpoint

    let mut de = DiskEngine::open(&cfg_path).unwrap();
    let rules: Vec<_> = de.pool.placement_rules().iter().map(|(id, rule)| (id, rule.clone())).collect();
    assert_eq!(rules, vec![(pin_id, pin.clone()), (colocate_id, colocate)]);

    de.remove_placement_rule(colocate_id).unwrap().unwrap();
    drop(de);
    let de = DiskEngine::open(&cfg_path).unwrap();
    let rules: Vec<_> = de.pool.placement_rules().iter().map(|(id, rule)| (id, rule.clone())).collect();
    assert_eq!(rules, vec![(pin_id, pin)]);
}

#[test]
fn a_kill_before_a_placement_rule_s_checkpoint_leaves_the_pool_without_it_and_otherwise_unchanged() {
    use mimisbrunnr_types::{PlacementRule, Query};
    // The rule's checkpoint is killed at each of its writes in turn, until one lets it finish.
    let mut kills_without_the_rule = 0;
    for writes_before_kill in 0.. {
        let (mut de, device, memory, objects) = killable_pool();
        let before = pool_contents(&de, &objects);
        let root_before = de.committed_root().lsn;

        device.writes_left.store(writes_before_kill, std::sync::atomic::Ordering::SeqCst);
        let seen = de.engine.resolve_tag_name("seen").unwrap();
        let second = PlacementRule::Colocate { query: Query::has_tag(seen) };
        let acknowledged = de.add_placement_rule(second.clone()).is_ok();
        drop(de);

        let de = open_on_memory(&memory);
        assert_alloc_tables_hold_every_committed_region(&de, &format!("killed after {writes_before_kill} writes"));
        let has_second = de.pool.placement_rules().iter().any(|(_, rule)| *rule == second);
        if has_second {
            assert!(de.committed_root().lsn > root_before, "killed after {writes_before_kill} writes, before the checkpoint committed, the rule is there");
        }
        if acknowledged {
            assert!(has_second, "an acknowledged rule survives the kill after it");
            assert!(kills_without_the_rule > 0);
            break;
        }
        if !has_second {
            assert_eq!(kills_without_the_rule, writes_before_kill, "a rule durable at one kill point stays durable at later ones");
            kills_without_the_rule += 1;
            assert_eq!(pool_contents(&de, &objects), before, "killed after {writes_before_kill} writes");
        }
    }
}

#[test]
fn an_administrative_change_whose_checkpoint_fails_is_undone_and_no_later_checkpoint_commits_it() {
    use mimisbrunnr_types::{ChunkParams, ChunkingAlgo, PlacementRule, Query};
    type Change = fn(&mut DiskEngine, &TempDir) -> Result<(), EngineError>;
    let changes: [(&str, Change); 7] = [
        ("add a placement rule", |de, _| {
            let seen = de.engine.resolve_tag_name("seen").unwrap();
            de.add_placement_rule(PlacementRule::Colocate { query: Query::has_tag(seen) }).map(drop)
        }),
        ("remove a placement rule", |de, _| {
            let first = de.pool.placement_rules().iter().next().unwrap().0;
            de.remove_placement_rule(first).map(drop)
        }),
        ("add a disk", |de, tmp| {
            de.add_disk(DiskSetup {
                device: DeviceSpec::whole(tmp.path().join("added.img")),
                disk_uuid: mimisbrunnr_pool::uuid_v4([5; 16]),
                media_type: MediaType::Ssd,
                tier: StorageTier::Cold,
                capacity_bytes: Some(8 << 20),
            })
            .map(drop)
        }),
        ("remove a disk", |de, _| de.remove_disk(0)),
        ("set a disk's tier", |de, _| de.set_disk_tier(0, StorageTier::Glacier)),
        ("set the roll-up threshold", |de, _| de.set_rollup_threshold(8)),
        ("set the default chunking", |de, _| {
            let fixed = ChunkParams { algo: ChunkingAlgo::FixedSize, min_size: 1024, avg_size: 1024, max_size: 1024 };
            de.set_default_chunking(fixed, 2048)
        }),
    ];
    let tmp = TempDir::new().unwrap();
    for (name, change) in changes {
        // Each write of the change's checkpoint in turn is the one that fails.
        for writes_before_kill in 0.. {
            let (mut de, device, memory, objects) = killable_pool();
            let before = pool_contents(&de, &objects);
            device.writes_left.store(writes_before_kill, std::sync::atomic::Ordering::SeqCst);
            let result = change(&mut de, &tmp);
            device.writes_left.store(usize::MAX, std::sync::atomic::Ordering::SeqCst);
            if result.is_ok() {
                assert!(writes_before_kill > 0, "{name}: a checkpoint writes");
                break;
            }
            assert_eq!(pool_contents(&de, &objects), before, "{name}, failed after {writes_before_kill} writes: undone in memory");
            de.checkpoint().unwrap();
            drop(de);
            let de = open_on_memory(&memory);
            assert_alloc_tables_hold_every_committed_region(&de, &format!("{name}, failed after {writes_before_kill} writes"));
            assert_eq!(pool_contents(&de, &objects), before, "{name}, failed after {writes_before_kill} writes: not committed later");
        }
    }
}

#[test]
fn a_second_disk_s_table_change_outlives_an_administrative_change_undone_at_any_write() {
    use mimisbrunnr_storage::{BucketAllocEntry, BucketKind};
    let entry = BucketAllocEntry::new(7, BucketKind::Data, 0, 4);
    for writes_before_kill in 0.. {
        let (mut setup, memory) = small_memory_pool();
        let second: Arc<dyn BlockDevice> = Arc::new(MemoryDevice::new(4 << 20));
        setup.disks.push(DiskSetup {
            device: DeviceSpec::whole("memory1"),
            disk_uuid: mimisbrunnr_pool::uuid_v4([1; 16]),
            media_type: MediaType::Ssd,
            tier: StorageTier::Warm,
            capacity_bytes: None,
        });
        let killed = Arc::new(KilledDevice { device: memory.clone(), writes_left: usize::MAX.into() });
        let primary: Arc<dyn BlockDevice> = killed.clone();
        let pool = PoolManager::create_with(setup, |disk| Ok(if disk.device == DeviceSpec::whole("memory0") { primary.clone() } else { second.clone() }));
        let mut de = DiskEngine::create_on(pool.unwrap()).unwrap();
        de.engine.bucket_alloc.entry(1).or_default().insert(2, entry); // of the 4 MiB disk's 4

        killed.writes_left.store(writes_before_kill, std::sync::atomic::Ordering::SeqCst);
        let result = de.set_disk_tier(1, StorageTier::Cold);
        killed.writes_left.store(usize::MAX, std::sync::atomic::Ordering::SeqCst);
        de.checkpoint().unwrap();
        drop(de);

        let devices = [DeviceSpec::whole("memory0"), DeviceSpec::whole("memory1")];
        let pool = PoolManager::open_with(&devices, |spec| Ok(if spec.to_string() == "memory0" { memory.clone() } else { second.clone() }));
        let reopened = DiskEngine::open_on(pool.unwrap()).unwrap();
        let table = reopened.engine.bucket_alloc.get(&1);
        assert_eq!(table.and_then(|table| table.get(2)), Some(&entry), "undone after {writes_before_kill} writes");
        if result.is_ok() {
            break;
        }
    }
}

#[test]
fn a_module_removal_before_a_crash_replays_as_deletes() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);

    let mut de = DiskEngine::create(cfg).unwrap();
    let (car, _) = install_car_vehicle(&mut de.engine);
    de.checkpoint().unwrap();
    de.engine.ontology.scrub(&"core".to_string(), mimisbrunnr_ontology::ScrubPolicy::RemoveUnique).unwrap();
    de.create_object(SYNC).unwrap(); // journals the pending deletes first
    drop(de);

    let de = DiskEngine::open(&cfg_path).unwrap();
    assert!(!de.engine.ontology.installed_modules.contains_key("core"));
    assert_eq!(de.engine.resolve_tag_name("car"), None);
    assert!(!de.engine.ontology.tags.contains_key(&car));
}

#[test]
fn removing_the_newest_tags_and_reopening_never_lowers_the_tag_counter() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);

    let mut de = DiskEngine::create(cfg).unwrap();
    let adhoc = de.engine.register_tag("adhoc");
    let (car, vehicle) = install_car_vehicle(&mut de.engine);
    let newest = car.max(vehicle);
    // Scrubbing the module removes the tags holding the largest ids.
    let module_id = de
        .engine
        .ontology
        .installed_modules
        .keys()
        .find(|id| id.as_str() != mimisbrunnr_ontology::LOCAL_MODULE_ID && id.as_str() != mimisbrunnr_ontology::CORE_MODULE_ID)
        .unwrap()
        .clone();
    de.engine.ontology.scrub(&module_id, mimisbrunnr_ontology::ScrubPolicy::RemoveUnique).unwrap();
    de.checkpoint().unwrap();
    drop(de);

    let mut de = DiskEngine::open(&cfg_path).unwrap();
    assert_eq!(de.engine.resolve_tag_name("car"), None);
    let later = de.engine.register_tag("later");
    assert!(later > newest, "{later:?} must be above the removed {newest:?}");
    let local = &de.engine.ontology.installed_modules[mimisbrunnr_ontology::LOCAL_MODULE_ID];
    assert_eq!(local.installed_tags, vec![adhoc, later]);
}

#[test]
fn disk_engine_read_blob_round_trips_in_memory() {
    let tmp = TempDir::new().unwrap();
    let (cfg, _) = small_pool(&tmp);
    let mut de = DiskEngine::create(cfg).unwrap();

    let oid = de.create_object(SYNC).unwrap();
    let res = de.write_blob(oid, b"phase-r0 payload", SYNC).unwrap();
    assert_eq!(res.original_size, 16);

    let got = de.read_blob(oid).unwrap();
    assert!(got.is_some(), "expected blob present after write_blob");
    assert_eq!(got.unwrap().len(), res.stored_size as usize);

    // Unknown oid → None.
    let ghost = ObjectId::from_parts(1, 9999);
    assert!(de.read_blob(ghost).unwrap().is_none());
}

#[test]
fn disk_engine_replays_wal_past_last_checkpoint() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);

    let mut de = DiskEngine::create(cfg).unwrap();
    let tag = de.engine.register_tag("checkpoint-tag");
    let oid1 = de.create_object(SYNC).unwrap();
    de.add_tag(oid1, tag, SYNC).unwrap();
    de.checkpoint().unwrap();

    // Add more state without committing — the WAL should carry these.
    let oid2 = de.create_object(SYNC).unwrap();
    de.add_tag(oid2, tag, SYNC).unwrap();
    drop(de);

    let de2 = DiskEngine::open(&cfg_path).unwrap();
    let tag2 = de2.engine.resolve_tag_name("checkpoint-tag").unwrap();
    let bm = de2.engine.query(&Query::has_tag(tag2)).unwrap();
    // Both objects survived: one via index blob, one via WAL replay.
    assert_eq!(bm.len(), 2, "expected both oids; got {bm:?}");
}

const BUFFERED: Durability = Durability::Buffered { max_delay: std::time::Duration::from_secs(1) };

#[test]
fn buffered_mutations_are_lost_without_a_seal_and_kept_by_a_later_sync() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);
    let mut de = DiskEngine::create(cfg).unwrap();
    let tag = de.engine.register_tag("seen");
    de.checkpoint().unwrap();
    let lost = de.create_object(BUFFERED).unwrap();
    de.add_tag(lost, tag, BUFFERED).unwrap();
    drop(de); // a crash before any seal

    let mut de = DiskEngine::open(&cfg_path).unwrap();
    assert!(de.engine.query(&Query::has_tag(tag)).unwrap().is_empty(), "never durable");
    let objects: Vec<ObjectId> = (0..100).map(|_| de.create_object(BUFFERED).unwrap()).collect();
    for oid in &objects {
        de.add_tag(*oid, tag, BUFFERED).unwrap();
    }
    let last = de.create_object(SYNC).unwrap(); // seals the 200 buffered entries with it
    drop(de);

    let de = DiskEngine::open(&cfg_path).unwrap();
    assert_eq!(de.engine.query(&Query::has_tag(tag)).unwrap().len(), 100);
    assert!(de.engine.record(last).is_some());
}

#[test]
fn flush_due_seals_buffered_mutations_only_after_their_deadline() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);
    let mut de = DiskEngine::create(cfg).unwrap();
    let tag = de.engine.register_tag("seen");
    de.checkpoint().unwrap();
    let before = de.engine.clock.now().physical_ns;
    let oid = de.create_object(BUFFERED).unwrap();
    de.add_tag(oid, tag, BUFFERED).unwrap();
    assert!(!de.flush_due(before).unwrap(), "the deadline is a second after the write");
    let after_deadline = before + 2_000_000_000;
    assert!(de.flush_due(after_deadline).unwrap());
    assert!(!de.flush_due(after_deadline).unwrap(), "nothing left to seal");
    drop(de);

    let de = DiskEngine::open(&cfg_path).unwrap();
    assert!(de.engine.terms.has(tag, oid));
}

const SECOND_NS: i64 = 1_000_000_000;

#[test]
fn without_a_driver_the_due_query_reports_an_overdue_checkpoint_and_a_checkpoint_clears_it() {
    use mimisbrunnr_engine::{CHECKPOINT_AFTER, CheckpointReason};
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);
    let mut de = DiskEngine::create(cfg).unwrap();
    let tag = de.engine.register_tag("seen");
    de.checkpoint().unwrap();
    let now = de.engine.clock.now().physical_ns;
    let overdue = now + CHECKPOINT_AFTER.as_nanos() as i64 + SECOND_NS;
    assert!(de.due(overdue).is_idle(), "nothing journaled since the checkpoint: nothing due however late");

    let oid = de.create_object(SYNC).unwrap();
    de.add_tag(oid, tag, SYNC).unwrap();
    assert_eq!(de.due(now).checkpoint, None, "the first mutation is younger than 30 s");
    assert_eq!(de.due(overdue).checkpoint, Some(CheckpointReason::Elapsed));
    let checkpoint_lsn = de.wal.last_checkpoint_lsn();
    de.checkpoint().unwrap();
    assert!(de.wal.last_checkpoint_lsn() > checkpoint_lsn);
    assert!(de.due(overdue).is_idle());

    // Entries replayed at mount are unflushed again: a checkpoint is due for them.
    let oid = de.create_object(SYNC).unwrap();
    de.add_tag(oid, tag, SYNC).unwrap();
    drop(de);
    let mut de = DiskEngine::open(&cfg_path).unwrap();
    assert!(de.wal.bytes_since_checkpoint() > 0);
    assert_eq!(de.run_due(overdue).unwrap().checkpoint, Some(CheckpointReason::Elapsed));
    assert!(de.due(overdue).is_idle());
    drop(de);
    let de = DiskEngine::open(&cfg_path).unwrap();
    assert!(de.due(overdue).is_idle(), "a checkpointed pool reopens with nothing due");
}

/// A shared fake clock for the driver, starting at `start_ns`.
fn fake_clock(start_ns: i64) -> (std::sync::Arc<std::sync::atomic::AtomicI64>, impl Fn() -> i64 + Send + 'static) {
    let now = std::sync::Arc::new(std::sync::atomic::AtomicI64::new(start_ns));
    let reader = now.clone();
    (now, move || reader.load(std::sync::atomic::Ordering::SeqCst))
}

/// Wait up to five seconds for `done` to hold on the locked engine.
fn wait_for(engine: &std::sync::Mutex<DiskEngine>, done: impl Fn(&DiskEngine) -> bool) -> bool {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if done(&engine.lock().unwrap()) {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    false
}

#[test]
fn the_driver_makes_buffered_mutations_durable_in_their_bound_and_checkpoints_idle_mutations() {
    use mimisbrunnr_engine::{CHECKPOINT_AFTER, Driver};
    use std::sync::{Arc, Mutex, atomic::Ordering};
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);
    let mut de = DiskEngine::create(cfg).unwrap();
    let tags: Vec<TagId> = (0..9).map(|index| de.engine.register_tag(&format!("seen-{index}"))).collect();
    de.checkpoint().unwrap();
    let start = de.engine.clock.now().physical_ns;
    let engine = Arc::new(Mutex::new(de));
    let (now, clock) = fake_clock(start);
    let driver = Driver::spawn(engine.clone(), clock, std::time::Duration::from_millis(2));

    let first = engine.lock().unwrap().create_object(BUFFERED).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    assert!(engine.lock().unwrap().wal.has_open_entries(), "inside its one-second bound it stays buffered");
    now.store(start + 2 * SECOND_NS, Ordering::SeqCst);
    assert!(wait_for(&engine, |de| !de.wal.has_open_entries()), "durable once its bound passes");

    // 10 000 mutations, buffered for an hour, no commit: the driver checkpoints them 30 s in.
    let hour = Durability::Buffered { max_delay: std::time::Duration::from_secs(3600) };
    let checkpoint_lsn = engine.lock().unwrap().wal.last_checkpoint_lsn();
    let objects: Vec<ObjectId> = {
        let mut de = engine.lock().unwrap();
        (0..1_000)
            .map(|_| {
                let oid = de.create_object(hour).unwrap();
                for tag in &tags {
                    de.add_tag(oid, *tag, hour).unwrap();
                }
                oid
            })
            .collect()
    };
    std::thread::sleep(std::time::Duration::from_millis(20));
    assert_eq!(engine.lock().unwrap().wal.last_checkpoint_lsn(), checkpoint_lsn, "not yet 30 s");
    now.store(start + 2 * SECOND_NS + CHECKPOINT_AFTER.as_nanos() as i64 + SECOND_NS, Ordering::SeqCst);
    assert!(wait_for(&engine, |de| de.wal.last_checkpoint_lsn() > checkpoint_lsn && de.due(i64::MAX).is_idle()));
    assert!(driver.take_error().is_none());
    drop(driver);
    drop(engine);

    let de = DiskEngine::open(&cfg_path).unwrap();
    assert!(de.engine.record(first).is_some());
    assert!(objects.iter().all(|oid| tags.iter().all(|tag| de.engine.terms.has(*tag, *oid))));
    assert_eq!(de.wal.bytes_since_checkpoint(), 0, "the trees hold everything: nothing to replay");
}

#[test]
fn pumping_the_journal_into_the_aggressive_band_wakes_the_driver_at_once() {
    use mimisbrunnr_engine::{Driver, ReclaimBand};
    use std::sync::{Arc, Mutex};
    let tmp = TempDir::new().unwrap();
    let (cfg, _) = small_pool(&tmp);
    let mut de = DiskEngine::create(cfg).unwrap();
    let tag = de.engine.register_tag("toggled");
    let oid = de.create_object(SYNC).unwrap();
    de.checkpoint().unwrap();
    let start = de.engine.clock.now().physical_ns;
    let checkpoint_lsn = de.wal.last_checkpoint_lsn();
    let engine = Arc::new(Mutex::new(de));
    let (_now, clock) = fake_clock(start);
    // An hour between polls and a clock that never moves: only the pressure hook wakes it.
    let driver = Driver::spawn(engine.clone(), clock, std::time::Duration::from_secs(3600));
    let mut pumped = 0;
    loop {
        let mut de = engine.lock().unwrap();
        // One jset each.
        if pumped % 2 == 0 {
            de.add_tag(oid, tag, SYNC).unwrap();
        } else {
            de.remove_tag(oid, tag, SYNC).unwrap();
        }
        pumped += 1;
        if ReclaimBand::of(de.wal.fill_percent()) >= ReclaimBand::Aggressive {
            break;
        }
        assert!(pumped < 100_000, "the journal never filled");
    }
    assert!(
        wait_for(&engine, |de| de.wal.last_checkpoint_lsn() > checkpoint_lsn
            && ReclaimBand::of(de.wal.fill_percent()) < ReclaimBand::Background),
        "woken by the aggressive band, the driver checkpointed and the journal drained"
    );
    assert!(driver.take_error().is_none());
}

#[test]
fn a_mutation_entering_the_stall_band_checkpoints_inline_without_a_driver() {
    use mimisbrunnr_engine::ReclaimBand;
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);
    let mut de = DiskEngine::create(cfg).unwrap();
    let tag = de.engine.register_tag("toggled");
    let oid = de.create_object(SYNC).unwrap();
    de.checkpoint().unwrap();
    let checkpoint_lsn = de.wal.last_checkpoint_lsn();
    let mut highest_fill = 0;
    let mut mutations = 0;
    let toggle = |de: &mut DiskEngine, mutations: &mut usize| {
        if mutations.is_multiple_of(2) {
            de.add_tag(oid, tag, SYNC).unwrap();
        } else {
            de.remove_tag(oid, tag, SYNC).unwrap();
        }
        *mutations += 1;
    };
    while de.wal.last_checkpoint_lsn() == checkpoint_lsn {
        toggle(&mut de, &mut mutations);
        highest_fill = highest_fill.max(de.wal.fill_percent());
        assert!(mutations < 100_000, "never checkpointed");
    }
    assert_eq!(ReclaimBand::of(highest_fill), ReclaimBand::Aggressive, "it checkpointed on entering the stall band");
    assert!(ReclaimBand::of(de.wal.fill_percent()) < ReclaimBand::Background);
    // The journal keeps taking mutations far past its own size, ending on the tag set.
    for _ in 0..mutations * 3 + 1 {
        toggle(&mut de, &mut mutations);
    }
    assert_eq!(mutations % 2, 1, "the last toggle set the tag");
    drop(de);
    let de = DiskEngine::open(&cfg_path).unwrap();
    assert!(de.engine.terms.has(tag, oid));
}

/// Members of collection `term_id` in sequence order, each checked against its order slot.
fn ordered_members(engine: &mut Engine, term_id: u64) -> Vec<ObjectId> {
    let members = engine.sequences.members(term_id).unwrap();
    for (order, oid) in &members {
        assert_eq!(engine.forward_index.slot(*oid, term_id), Some(*order), "{oid:?}'s slot equals its key");
    }
    members.into_iter().map(|(_, oid)| oid).collect()
}

/// Keys and labels of each collection flavour and key option.
const COLLECTIONS: &str = r#"
[module]
id = "collections"
version = "1.0.0"
name = "Collections"

[[tags]]
name = "playlist"
kind = "attribute"
value_type = "text"
collection = "ordered"

[[tags]]
name = "top"
kind = "label"
collection = "ranked"

[[tags]]
name = "queue"
kind = "label"
collection = "ordered"

[[tags]]
name = "build-state"
kind = "attribute"
value_type = "text"
single = true

[[tags]]
name = "year"
kind = "attribute"
value_type = "int"

[[tags]]
name = "location"
kind = "attribute"
value_type = "text"
hierarchy = "/"
"#;

fn install_collections(engine: &mut Engine) {
    engine.install_ontology_module(parse(COLLECTIONS).unwrap()).unwrap();
}

#[test]
fn a_1000_member_playlist_keeps_its_order_through_inserts_a_renumber_and_reopen() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);
    let mut de = DiskEngine::create(cfg).unwrap();
    de.install_ontology_module(parse(COLLECTIONS).unwrap(), SYNC).unwrap();
    let playlist = de.engine.resolve_tag_name("playlist").unwrap();
    let workout = Value::Text("workout".into());
    let mut expected = Vec::new();
    for _ in 0..1_000 {
        let oid = de.create_object(BUFFERED).unwrap();
        de.set_attr(oid, playlist, workout.clone(), BUFFERED).unwrap();
        let term = de.engine.terms.id_of(playlist, &workout).unwrap();
        de.append_to_collection(oid, term, BUFFERED).unwrap();
        expected.push(oid);
    }
    let term = de.engine.terms.id_of(playlist, &workout).unwrap();
    // Insert repeatedly just after member 10 until the gap closes and forces a renumber.
    for _ in 0..25 {
        let oid = de.create_object(BUFFERED).unwrap();
        de.set_attr(oid, playlist, workout.clone(), BUFFERED).unwrap();
        de.insert_into_collection(oid, term, Some(expected[10]), Some(expected[11]), BUFFERED).unwrap();
        expected.insert(11, oid);
    }
    de.commit().unwrap();
    let journaled = de.wal.entries_from(de.primary_device.as_ref(), 0).unwrap();
    let renumbered = journaled.iter().any(|entry| entry.op_kind == mimisbrunnr_journal::WalOpKind::RenumberSequence as u8);
    assert!(renumbered, "25 inserts into one 2²⁰ gap renumber");
    assert_eq!(ordered_members(&mut de.engine, term), expected);
    de.checkpoint().unwrap();
    // After the checkpoint, journaled only: one more move to the front.
    let moved = expected.remove(500);
    de.insert_into_collection(moved, term, None, Some(expected[0]), SYNC).unwrap();
    expected.insert(0, moved);
    drop(de);

    let mut de = DiskEngine::open(&cfg_path).unwrap();
    assert_eq!(ordered_members(&mut de.engine, term), expected);
}

#[test]
fn set_order_is_refused_outside_ordered_and_ranked_collections() {
    let mut e = Engine::new(1);
    install_collections(&mut e);
    let plain = e.register_tag("plain");
    let oid = e.create_object().unwrap();
    e.add_tag(oid, plain).unwrap();
    let term = u64::from(plain.raw());
    assert!(matches!(e.set_order(oid, term, 1), Err(EngineError::NotSequenced { term_id }) if term_id == term));
    let year = e.resolve_tag_name("year").unwrap();
    e.set_attr(oid, year, Value::Int(2026)).unwrap();
    let year_term = e.terms.id_of(year, &Value::Int(2026)).unwrap();
    assert!(matches!(e.set_order(oid, year_term, 1), Err(EngineError::NotSequenced { .. })));
    let queue = e.resolve_tag_name("queue").unwrap();
    e.add_tag(oid, queue).unwrap();
    e.set_order(oid, u64::from(queue.raw()), 1).unwrap();
}

#[test]
fn a_value_of_the_wrong_type_for_its_key_fails() {
    let mut e = Engine::new(1);
    install_collections(&mut e);
    let year = e.resolve_tag_name("year").unwrap();
    let oid = e.create_object().unwrap();
    let err = e.set_attr(oid, year, Value::Text("2026".into())).unwrap_err();
    assert!(matches!(err, EngineError::ValueType { key, expected: mimisbrunnr_types::ValueType::Int } if key == year));
    assert!(e.assertions(oid).is_empty(), "nothing was set");
    e.set_attr(oid, year, Value::Int(2026)).unwrap();
}

#[test]
fn setting_a_single_valued_key_replaces_its_value_before_and_after_replay() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);
    let mut de = DiskEngine::create(cfg).unwrap();
    de.install_ontology_module(parse(COLLECTIONS).unwrap(), SYNC).unwrap();
    let build_state = de.engine.resolve_tag_name("build-state").unwrap();
    let (current, stale) = (Value::Text("current".into()), Value::Text("stale".into()));
    let oid = de.create_object(SYNC).unwrap();
    de.set_attr(oid, build_state, current.clone(), SYNC).unwrap();
    de.checkpoint().unwrap();
    de.set_attr(oid, build_state, stale.clone(), SYNC).unwrap(); // journaled only
    let values = |engine: &Engine| -> Vec<Value> {
        engine
            .assertions(oid)
            .into_iter()
            .filter_map(|(assertion, _)| match assertion {
                Assertion::Attr { key, value } if key == build_state => Some(value),
                _ => None,
            })
            .collect()
    };
    let holds_current = |engine: &Engine| {
        engine.terms.values_for(build_state, &current).contains(oid.to_u64())
    };
    assert_eq!(values(&de.engine), vec![stale.clone()]);
    assert!(!holds_current(&de.engine), "the replaced value leaves its postings");
    drop(de);

    let de = DiskEngine::open(&cfg_path).unwrap();
    assert_eq!(values(&de.engine), vec![stale], "replay replaces it too");
    assert!(!holds_current(&de.engine));
}

#[test]
fn a_hierarchical_key_installs_and_its_separator_round_trips_through_reopen() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);
    let mut de = DiskEngine::create(cfg).unwrap();
    de.install_ontology_module(parse(COLLECTIONS).unwrap(), SYNC).unwrap();
    de.checkpoint().unwrap();
    drop(de);
    let de = DiskEngine::open(&cfg_path).unwrap();
    let location = de.engine.resolve_tag_name("location").unwrap();
    assert_eq!(de.engine.ontology.tags[&location].key_options.hierarchy_sep, Some('/'));
    let top = de.engine.resolve_tag_name("top").unwrap();
    assert_eq!(de.engine.ontology.tags[&top].collection, mimisbrunnr_types::Collection::Ranked);
}

#[test]
fn moving_one_object_from_a_b_to_c_b_changes_only_its_leaf_and_roll_ups_follow_through_reopen() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);
    let mut de = DiskEngine::create(cfg).unwrap();
    de.install_ontology_module(parse(COLLECTIONS).unwrap(), SYNC).unwrap();
    let location = de.engine.resolve_tag_name("location").unwrap();
    let text = |path: &str| Value::Text(path.into());
    let (moved, stays) = (de.create_object(SYNC).unwrap(), de.create_object(SYNC).unwrap());
    for oid in [moved, stays] {
        de.set_attr(oid, location, text("/a/b"), SYNC).unwrap();
    }
    let a_b = de.engine.terms.id_of(location, &text("/a/b")).unwrap();
    let a = de.engine.terms.id_of(location, &text("/a")).unwrap();
    de.remove_attr(moved, location, &text("/a/b"), SYNC).unwrap();
    de.set_attr(moved, location, text("/c/b"), SYNC).unwrap();
    let c_b = de.engine.terms.id_of(location, &text("/c/b")).unwrap();
    assert_eq!(de.engine.forward_index.entry_of(moved).unwrap().terms.iter().copied().collect::<Vec<_>>(), [c_b]);
    assert_eq!(de.engine.terms.id_of(location, &text("/a/b")), Some(a_b), "the old nodes never change");
    assert_eq!(de.engine.terms.id_of(location, &text("/a")), Some(a));
    assert!(de.engine.terms.members_of(a_b).unwrap().contains(stays.to_u64()));
    assert!(!de.engine.terms.members_of(a_b).unwrap().contains(moved.to_u64()));

    // Seventy files under `/r` give `/r` a roll-up; one object holding two of them
    // stays in it until both are gone.
    let files: Vec<ObjectId> = (0..70)
        .map(|index| {
            let oid = de.create_object(SYNC).unwrap();
            de.set_attr(oid, location, text(&format!("/r/x{index}")), SYNC).unwrap();
            oid
        })
        .collect();
    let r = de.engine.terms.id_of(location, &text("/r")).unwrap();
    let rollup = de.engine.terms.rollup(r).expect("past the threshold");
    de.set_attr(files[0], location, text("/r/second"), SYNC).unwrap();
    de.remove_attr(files[0], location, &text("/r/x0"), SYNC).unwrap();
    assert!(de.engine.terms.rollup_members(rollup).unwrap().contains(files[0].to_u64()), "still under /r");
    de.remove_attr(files[0], location, &text("/r/second"), SYNC).unwrap();
    assert!(!de.engine.terms.rollup_members(rollup).unwrap().contains(files[0].to_u64()));
    let members = de.engine.terms.rollup_members(rollup).unwrap().clone();
    assert_eq!(members.len(), 69);
    drop(de); // journaled only

    let mut de = DiskEngine::open(&cfg_path).unwrap();
    assert_eq!(de.engine.terms.rollup_members(rollup).as_ref(), Some(&members), "replay rebuilds the roll-up");
    let values = |de: &DiskEngine, oid: ObjectId| -> Vec<(Assertion, TagOrigin)> { de.engine.assertions(oid) };
    assert_eq!(values(&de, moved), [(Assertion::Attr { key: location, value: text("/c/b") }, TagOrigin::Direct)]);
    de.checkpoint().unwrap();
    drop(de);
    let de = DiskEngine::open(&cfg_path).unwrap();
    assert_eq!(de.engine.terms.rollup_members(rollup).as_ref(), Some(&members), "and the checkpoint keeps it");
    assert_eq!(values(&de, moved), [(Assertion::Attr { key: location, value: text("/c/b") }, TagOrigin::Direct)]);
}

#[test]
fn declaring_an_existing_key_single_reports_objects_holding_several_values_and_changes_none() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);
    let mut de = DiskEngine::create(cfg).unwrap();
    let multi = COLLECTIONS.replace("single = true\n", "");
    de.install_ontology_module(parse(&multi).unwrap(), SYNC).unwrap();
    let build_state = de.engine.resolve_tag_name("build-state").unwrap();
    let (both, one) = (de.create_object(SYNC).unwrap(), de.create_object(SYNC).unwrap());
    for value in ["current", "stale"] {
        de.set_attr(both, build_state, Value::Text(value.into()), SYNC).unwrap();
    }
    de.set_attr(one, build_state, Value::Text("current".into()), SYNC).unwrap();
    let assertions = de.engine.assertions(both);

    let err = de.upgrade_ontology_module(parse(COLLECTIONS).unwrap(), SYNC).unwrap_err();
    assert!(matches!(&err, EngineError::SeveralValues { key, objects } if *key == build_state && objects == &vec![both]));
    assert!(!de.engine.ontology.tags[&build_state].key_options.single, "the key stays multi-valued");
    assert_eq!(de.engine.assertions(both), assertions, "no value was dropped");

    de.remove_attr(both, build_state, &Value::Text("stale".into()), SYNC).unwrap();
    de.upgrade_ontology_module(parse(COLLECTIONS).unwrap(), SYNC).unwrap();
    drop(de);
    let de = DiskEngine::open(&cfg_path).unwrap();
    assert!(de.engine.ontology.tags[&build_state].key_options.single, "the upgrade is journaled");
}

#[test]
fn a_ranked_collection_scans_in_score_order() {
    let mut e = Engine::new(1);
    install_collections(&mut e);
    let top = e.resolve_tag_name("top").unwrap();
    let term = u64::from(top.raw());
    let scores = [3.5f32, -1.0, 9.25, 0.0, 2.0];
    let objects: Vec<ObjectId> = scores.iter().map(|_| e.create_object().unwrap()).collect();
    for (oid, score) in objects.iter().zip(scores) {
        e.add_tag(*oid, top).unwrap();
        e.set_order(*oid, term, mimisbrunnr_index::encode_score(score)).unwrap();
    }
    let by_score: Vec<ObjectId> = [1, 3, 4, 0, 2].map(|index| objects[index]).into();
    assert_eq!(ordered_members(&mut e, term), by_score);
    let outsider = e.create_object().unwrap();
    assert!(matches!(e.set_order(outsider, term, 1), Err(EngineError::NotInCollection { .. })));
}

#[test]
fn removing_moving_and_deleting_a_member_read_only_its_own_sequence_key() {
    let mut e = Engine::new(1);
    install_collections(&mut e);
    let playlist = e.resolve_tag_name("queue").unwrap();
    let term = u64::from(playlist.raw());
    let objects: Vec<ObjectId> = (0..10).map(|_| e.create_object().unwrap()).collect();
    for (index, oid) in objects.iter().enumerate() {
        e.add_tag(*oid, playlist).unwrap();
        e.set_order(*oid, term, (index as u64 + 1) << 20).unwrap();
    }
    let scans = e.sequences.scan_count();
    e.remove_tag(objects[2], playlist).unwrap();
    e.set_order(objects[5], term, 1).unwrap();
    e.delete_object(objects[7]).unwrap();
    assert_eq!(e.sequences.scan_count(), scans, "no range read of the sequence");
    let members = ordered_members(&mut e, term);
    assert_eq!(members.len(), 8);
    assert_eq!(members[0], objects[5]);
    assert!(!members.contains(&objects[2]) && !members.contains(&objects[7]));
}

#[test]
fn term_ids_are_identical_after_reopen_and_after_journal_replay() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);
    let mut de = DiskEngine::create(cfg).unwrap();
    let key = de.engine.register_tag("name");
    let oid = de.create_object(SYNC).unwrap();
    let committed = Value::Text("committed".into());
    let removed = Value::Text("set then removed".into());
    let journaled = Value::Text("journaled after the checkpoint".into());
    de.set_attr(oid, key, committed.clone(), SYNC).unwrap();
    de.set_attr(oid, key, removed.clone(), SYNC).unwrap();
    de.remove_attr(oid, key, &removed, SYNC).unwrap();
    de.checkpoint().unwrap();
    de.set_attr(oid, key, journaled.clone(), SYNC).unwrap();
    de.remove_attr(oid, key, &committed, SYNC).unwrap();
    let ids: Vec<Option<u64>> =
        [&committed, &removed, &journaled].map(|value| de.engine.terms.id_of(key, value)).into();
    let next_term_id = de.engine.terms.next_term_id();
    drop(de);

    let mut de2 = DiskEngine::open(&cfg_path).unwrap();
    let reopened: Vec<Option<u64>> =
        [&committed, &removed, &journaled].map(|value| de2.engine.terms.id_of(key, value)).into();
    assert_eq!(reopened, ids);
    assert!(ids.iter().all(Option::is_some));
    assert_eq!(de2.engine.terms.next_term_id(), next_term_id);
    // The journaled removal replays by its term; the journaled value is found.
    assert!(de2.engine.terms.values_for(key, &committed).is_empty());
    assert_eq!(de2.engine.terms.values_for(key, &journaled).len(), 1);
    assert!(de2.engine.terms.values_for(key, &removed).is_empty());
    // A new value continues from the counter, never reusing an id.
    let fresh = de2.create_object(SYNC).unwrap();
    de2.set_attr(fresh, key, Value::Int(1), SYNC).unwrap();
    assert_eq!(de2.engine.terms.id_of(key, &Value::Int(1)), Some(next_term_id));
}

#[test]
fn added_disks_take_ids_from_the_disk_counter_which_survives_reopen() {
    let tmp = TempDir::new().unwrap();
    let (cfg, mut devices) = small_pool(&tmp);
    let mut de = DiskEngine::create(cfg).unwrap();
    let new_disk = |id: u8| DiskSetup {
        device: DeviceSpec::whole(tmp.path().join(format!("disk{id}.img"))),
        disk_uuid: mimisbrunnr_pool::uuid_v4([id; 16]),
        media_type: MediaType::Ssd,
        tier: StorageTier::Warm,
        capacity_bytes: Some(16 * 1024 * 1024),
    };
    for id in 1..=3 {
        assert_eq!(de.add_disk(new_disk(id)).unwrap(), u16::from(id));
        devices.push(new_disk(id).device);
    }
    de.remove_disk(2).unwrap();
    // remove_disk only marks Draining; disk count stays.
    assert_eq!(de.status().unwrap().pool.disk_count, 4);
    assert_eq!(de.committed_root().id_counter(IdKind::Disk), 4);
    de.close().unwrap();

    let mut reopened = DiskEngine::open(&devices).unwrap();
    assert_eq!(reopened.status().unwrap().pool.disks[2].state, DiskState::Draining);
    assert_eq!(reopened.add_disk(new_disk(4)).unwrap(), 4);
    assert_eq!(reopened.committed_root().id_counter(IdKind::Disk), 5);
}

/// A pool of `count` disks: disk 0 the 32 MiB journal disk, the rest 4 MiB, tiers alternating.
fn pool_of(tmp: &TempDir, count: u16) -> (PoolSetup, Vec<DeviceSpec>) {
    let (mut cfg, mut devices) = small_pool(tmp);
    for id in 1..count {
        let device = DeviceSpec::whole(tmp.path().join(format!("disk{id}.img")));
        devices.push(device.clone());
        cfg.disks.push(DiskSetup {
            device,
            disk_uuid: mimisbrunnr_pool::uuid_v4([id as u8; 16]),
            media_type: if id % 2 == 0 { MediaType::Hdd } else { MediaType::SdEmmc },
            tier: if id % 2 == 0 { StorageTier::Cold } else { StorageTier::Warm },
            capacity_bytes: Some(4 * 1024 * 1024),
        });
    }
    (cfg, devices)
}

/// The descriptors the committed root's `DiskDescriptors` tree holds on disk.
fn stored_descriptors(de: &DiskEngine) -> mimisbrunnr_pool::DiskDescriptorSet {
    let root = de.committed_root().first_copy(mimisbrunnr_storage::BtreeKind::DiskDescriptors);
    let offset = root.byte_offset(de.superblock.bucket_size_log2);
    mimisbrunnr_pool::DiskDescriptorSet::load_from_region(de.primary_device.as_ref(), offset, 1).unwrap()
}

#[test]
fn pools_of_one_and_twenty_disks_reopen_listing_every_disk_from_its_descriptor() {
    for count in [1u16, 20] {
        let tmp = TempDir::new().unwrap();
        let (cfg, cfg_path) = pool_of(&tmp, count);
        let mut de = DiskEngine::create(cfg).unwrap();
        de.checkpoint().unwrap();
        assert_eq!(stored_descriptors(&de).len(), usize::from(count));
        drop(de);
        let reopened = DiskEngine::open(&cfg_path).unwrap();
        let status = reopened.status().unwrap().pool;
        assert_eq!(status.disk_count, u32::from(count), "{count} disks");
        for disk in &status.disks {
            assert_eq!(disk.state, DiskState::Online);
            let superblock = reopened.pool.disk_superblock(disk.disk_id).unwrap();
            assert_eq!(reopened.pool.descriptors().get(disk.disk_id).unwrap().disk_uuid, superblock.disk_uuid);
            if disk.disk_id > 0 {
                assert_eq!(disk.capacity_bytes, 4 * 1024 * 1024);
                assert_eq!(disk.media_type == MediaType::Hdd, disk.disk_id % 2 == 0);
            }
        }
    }
}

#[test]
fn a_missing_disk_opens_faulted_with_its_descriptor_capacity_and_comes_back_with_its_device() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = pool_of(&tmp, 3);
    let mut de = DiskEngine::create(cfg).unwrap();
    de.checkpoint().unwrap();
    drop(de);

    let degraded = DiskEngine::open(&cfg_path[..2]).unwrap();
    let status = degraded.status().unwrap().pool;
    let missing = status.disks.iter().find(|disk| disk.disk_id == 2).unwrap();
    assert_eq!((missing.state, missing.device.as_ref()), (DiskState::Faulted, None));
    assert_eq!(missing.capacity_bytes, 4 * 1024 * 1024, "from the descriptor's bucket_count");
    assert_eq!(status.faulted_disks, [2]);
    drop(degraded);

    let whole = DiskEngine::open(&cfg_path).unwrap();
    assert!(whole.status().unwrap().pool.disks.iter().all(|disk| disk.state == DiskState::Online));
}

#[test]
fn a_grown_device_opens_with_its_new_capacity_and_the_descriptor_follows_at_the_next_checkpoint() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = pool_of(&tmp, 2);
    let mut de = DiskEngine::create(cfg).unwrap();
    de.checkpoint().unwrap();
    drop(de);
    std::fs::OpenOptions::new().write(true).open(tmp.path().join("disk1.img")).unwrap().set_len(8 * 1024 * 1024).unwrap();

    let mut grown = DiskEngine::open(&cfg_path).unwrap();
    let disk = grown.status().unwrap().pool.disks.into_iter().find(|disk| disk.disk_id == 1).unwrap();
    assert_eq!(disk.capacity_bytes, 8 * 1024 * 1024);
    assert_eq!(stored_descriptors(&grown).get(1).unwrap().bucket_count, 4, "unchanged until a checkpoint");
    grown.checkpoint().unwrap();
    assert_eq!(stored_descriptors(&grown).get(1).unwrap().bucket_count, 8);
}

#[test]
fn changing_a_disk_tier_rewrites_no_superblock_and_survives_reopen() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = pool_of(&tmp, 2);
    let mut de = DiskEngine::create(cfg).unwrap();
    let superblocks = || -> Vec<u8> {
        ["disk0.img", "disk1.img"]
            .iter()
            .flat_map(|name| {
                let bytes = std::fs::read(tmp.path().join(name)).unwrap();
                [&bytes[..8192], &bytes[bytes.len() - 4096..]].concat()
            })
            .collect()
    };
    let before = superblocks();
    de.set_disk_tier(1, StorageTier::Glacier).unwrap();
    assert_eq!(superblocks(), before, "no superblock copy changed");
    drop(de);
    let reopened = DiskEngine::open(&cfg_path).unwrap();
    assert_eq!(reopened.pool.descriptors().get(1).unwrap().tier, StorageTier::Glacier);
}

#[test]
fn the_pool_state_record_s_tunables_and_error_log_survive_reopen_through_the_root_list() {
    use mimisbrunnr_pool::{ErrorEntry, PoolStateRecord};
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);
    let mut de = DiskEngine::create(cfg).unwrap();
    assert_eq!(de.pool.state().record, PoolStateRecord::default());
    let record = &mut de.pool.state_mut().record;
    record.copygc_reserve_pct = 13;
    record.move_bytes_in_flight = 1 << 20;
    record.log_error(ErrorEntry { lsn: 42, time_ns: 7, kind: 2, detail: b"read failed".to_vec() });
    let expected = record.clone();
    de.checkpoint().unwrap();
    assert!(!de.committed_root().first_copy(mimisbrunnr_storage::BtreeKind::PoolState).is_null());
    drop(de);
    let reopened = DiskEngine::open(&cfg_path).unwrap();
    assert_eq!(reopened.pool.state().record, expected);
}

#[test]
fn a_pool_roll_up_threshold_of_8_rolls_up_subtrees_past_8_and_survives_reopen() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);
    let mut de = DiskEngine::create(cfg).unwrap();
    de.install_ontology_module(parse(COLLECTIONS).unwrap(), SYNC).unwrap();
    let location = de.engine.resolve_tag_name("location").unwrap();
    let place = |de: &mut DiskEngine, path: String| {
        let oid = de.create_object(SYNC).unwrap();
        de.set_attr(oid, location, Value::Text(path), SYNC).unwrap();
    };
    for room in 0..10 {
        place(&mut de, format!("/d/room{room}"));
    }
    let node = |de: &DiskEngine, path: &str| de.engine.terms.id_of(location, &Value::Text(path.into())).unwrap();
    assert_eq!(de.engine.terms.rollup_of(node(&de, "/d")).unwrap(), None, "under the default 64");
    de.set_rollup_threshold(8).unwrap();
    assert!(de.engine.terms.rollup_of(node(&de, "/d")).unwrap().is_some(), "reworked past 8");
    drop(de);

    let mut reopened = DiskEngine::open(&cfg_path).unwrap();
    assert_eq!(reopened.pool.state().record.rollup_threshold, 8);
    assert_eq!(reopened.engine.terms.rollup_threshold(), 8);
    assert!(reopened.engine.terms.rollup_of(node(&reopened, "/d")).unwrap().is_some());
    for room in 0..9 {
        place(&mut reopened, format!("/e/room{room}"));
    }
    assert!(reopened.engine.terms.rollup_of(node(&reopened, "/e")).unwrap().is_some(), "new paths follow 8");
}

#[test]
fn a_write_takes_the_pool_default_chunking_above_its_threshold_and_it_survives_reopen() {
    use mimisbrunnr_types::{ChunkParams, ChunkingAlgo};
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);
    let mut de = DiskEngine::create(cfg).unwrap();
    let small = de.create_object(SYNC).unwrap();
    assert_eq!(de.write_blob(small, &[7; 4096], SYNC).unwrap().chunking, None, "the format default is no chunking");
    let fixed = ChunkParams { algo: ChunkingAlgo::FixedSize, min_size: 1024, avg_size: 1024, max_size: 1024 };
    de.set_default_chunking(fixed, 2048).unwrap();
    assert_eq!(de.write_blob(small, &[7; 2048], SYNC).unwrap().chunking, None, "at the threshold: never cut");
    assert_eq!(de.write_blob(small, &[7; 2049], SYNC).unwrap().chunking, Some(fixed));
    drop(de);
    let reopened = DiskEngine::open(&cfg_path).unwrap();
    assert_eq!((reopened.engine.default_chunking, reopened.engine.default_chunking_threshold), (fixed, 2048));
    assert_eq!(reopened.pool.state().record.default_chunking.params(), Some(fixed));
}

#[test]
fn disk_engine_status_carries_index_sizes() {
    let tmp = TempDir::new().unwrap();
    let (cfg, _) = small_pool(&tmp);
    let mut de = DiskEngine::create(cfg).unwrap();
    let tag = de.engine.register_tag("s");
    let oid = de.create_object(SYNC).unwrap();
    de.add_tag(oid, tag, SYNC).unwrap();

    let st = de.status().unwrap();
    assert_eq!(st.object_count, 1);
    assert!(st.tag_count >= 1);
    assert!(st.wal_next_lsn >= 2); // CreateObject + AddTag
}

#[test]
fn snapshot_create_returns_not_implemented() {
    let tmp = TempDir::new().unwrap();
    let (cfg, _) = small_pool(&tmp);
    let mut de = DiskEngine::create(cfg).unwrap();
    let err = de.snapshot_create(Some("v1".into())).unwrap_err();
    assert!(matches!(err, EngineError::NotImplemented(_)));
}

#[test]
fn reconcile_step_returns_zero() {
    let tmp = TempDir::new().unwrap();
    let (cfg, _) = small_pool(&tmp);
    let mut de = DiskEngine::create(cfg).unwrap();
    assert_eq!(de.reconcile_step(100).unwrap(), 0);
}

#[test]
fn disk_engine_persists_attr_through_round_trip() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);

    let mut de = DiskEngine::create(cfg).unwrap();
    let key = de.engine.register_tag("year");
    let oid = de.create_object(SYNC).unwrap();
    de.set_attr(oid, key, Value::Int(2024), SYNC).unwrap();
    de.checkpoint().unwrap();
    drop(de);

    let de2 = DiskEngine::open(&cfg_path).unwrap();
    let key2 = de2.engine.resolve_tag_name("year").unwrap();
    let bm = de2.engine.terms.values_for(key2, &Value::Int(2024));
    assert_eq!(bm.len(), 1);
    // The forward entry reads its value back through the term table.
    let asserts = de2.engine.assertions(oid);
    assert_eq!(asserts[0].0, Assertion::Attr { key: key2, value: Value::Int(2024) });
}

#[test]
fn engine_subscriptions_field_exposes_pending_events() {
    let mut e = Engine::new(1);
    let tag = e.register_tag("watch");
    let id = e
        .subscribe(
            "x".into(),
            Query::has_tag(tag),
            ChangeInterest::ALL,
            Retention::default(),
        )
        .unwrap();
    let oid = e.create_object().unwrap();
    e.add_tag(oid, tag).unwrap();
    // Inverted index has a slot for the watched tag.
    assert!(e.subscriptions.tag_to_subs.contains_key(&tag));
    let drained = e.subscriptions.drain(id);
    assert!(!drained.is_empty());
}

#[test]
fn register_tag_is_idempotent_by_name() {
    let mut e = Engine::new(1);
    let a = e.register_tag("dup");
    let b = e.register_tag("dup");
    assert_eq!(a, b);
}

// ----------------------------------------------------------------------
// DiskEngine::open_read_only
// ----------------------------------------------------------------------

#[test]
fn open_read_only_round_trip_preserves_state() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);

    let mut de = DiskEngine::create(cfg).unwrap();
    let tag = de.engine.register_tag("ro_tag");
    let oid = de.create_object(SYNC).unwrap();
    de.add_tag(oid, tag, SYNC).unwrap();
    de.checkpoint().unwrap();
    drop(de);

    let de_ro = DiskEngine::open_read_only(&cfg_path).unwrap();
    assert!(de_ro.is_read_only());
    let tag2 = de_ro.engine.resolve_tag_name("ro_tag").unwrap();
    assert_eq!(tag2, tag);
    let bm = de_ro.engine.query(&Query::has_tag(tag2)).unwrap();
    assert_eq!(bm.len(), 1);
}

#[test]
fn open_read_only_rejects_add_tag() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);

    {
        let mut de = DiskEngine::create(cfg).unwrap();
        de.checkpoint().unwrap();
    }

    let mut de_ro = DiskEngine::open_read_only(&cfg_path).unwrap();
    let tag = de_ro.engine.register_tag("ghost");
    let ghost = ObjectId::from_parts(1, 0);
    let err = de_ro.add_tag(ghost, tag, SYNC).unwrap_err();
    assert!(matches!(err, EngineError::ReadOnly));
}

#[test]
fn open_read_only_rejects_commit() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);

    {
        let mut de = DiskEngine::create(cfg).unwrap();
        de.checkpoint().unwrap();
    }

    let mut de_ro = DiskEngine::open_read_only(&cfg_path).unwrap();
    let err = de_ro.checkpoint().unwrap_err();
    assert!(matches!(err, EngineError::ReadOnly));
}

#[test]
fn open_read_only_twice_in_succession_succeeds() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);

    {
        let mut de = DiskEngine::create(cfg).unwrap();
        de.checkpoint().unwrap();
    }

    let de1 = DiskEngine::open_read_only(&cfg_path).unwrap();
    drop(de1);
    let de2 = DiskEngine::open_read_only(&cfg_path).unwrap();
    assert!(de2.is_read_only());
}

#[test]
fn read_only_then_mutating_open_sees_subsequent_changes() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);

    {
        let mut de = DiskEngine::create(cfg).unwrap();
        de.checkpoint().unwrap();
    }

    // Read-only open observes the empty post-commit state.
    let de_ro1 = DiskEngine::open_read_only(&cfg_path).unwrap();
    assert!(de_ro1.engine.resolve_tag_name("fresh").is_none());
    drop(de_ro1);

    // Sequential RW open adds a tag and commits.
    {
        let mut de = DiskEngine::open(&cfg_path).unwrap();
        let tag = de.engine.register_tag("fresh");
        let oid = de.create_object(SYNC).unwrap();
        de.add_tag(oid, tag, SYNC).unwrap();
        de.checkpoint().unwrap();
    }

    // Re-RO-open sees the new tag.
    let de_ro2 = DiskEngine::open_read_only(&cfg_path).unwrap();
    assert!(de_ro2.engine.resolve_tag_name("fresh").is_some());
}

// ----------------------------------------------------------------------
// Per-region index persistence (ChunkIndex / KvIndex)
// ----------------------------------------------------------------------

#[test]
fn fresh_pool_open_before_first_commit_sees_empty_migrated_indices() {
    // Sanity: the migrated-index regions are zero-filled at format time, so
    // an `open` against a freshly-created pool that hasn't been committed
    // must succeed and see empty ChunkIndex / KvIndex states.
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);
    {
        let _de = DiskEngine::create(cfg).unwrap();
        // Drop without committing.
    }
    let de = DiskEngine::open(&cfg_path).unwrap();
    assert_eq!(de.engine.chunk_index.chunk_count(), 0);
    assert_eq!(de.engine.terms.terms_total(), 0);
}

// ----------------------------------------------------------------------
// Per-region index persistence (Forward / Tag / Range)
// ----------------------------------------------------------------------

#[test]
fn fresh_pool_open_before_first_commit_sees_empty_r1b2_indices() {
    // All five migrated regions are zero-filled at format time, so an
    // `open` against a freshly-created pool must succeed and see empty
    // forward / tag / range states alongside the chunk / kv indices.
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);
    {
        let _de = DiskEngine::create(cfg).unwrap();
        // Drop without committing.
    }
    let de = DiskEngine::open(&cfg_path).unwrap();
    assert_eq!(de.engine.forward_index.count(), 0);
    assert_eq!(de.engine.terms.tags_total(), 0);
    assert_eq!(de.engine.terms.terms_total(), 0);
}

#[test]
fn recovery_after_10_000_journal_commits_across_buckets_reproduces_the_state() {
    // Every mutation commits one jset; the 4-bucket journal holds 1 024 single-entry sets,
    // so 10 000 of them wrap it several times, reusing buckets freed by checkpoints.
    // On the in-memory device: on a file, each commit's fsync costs about 46 s in all.
    let (setup, device) = small_memory_pool();
    let mut de = create_on_memory(setup, &device);
    let seen = de.engine.register_tag("seen");
    let objects: Vec<ObjectId> = (0..100).map(|_| de.create_object(SYNC).unwrap()).collect();
    // Rounds of 100 mutations alternately tag and untag every object; round 100 tags
    // the even objects only.
    for step in 0..10_050 {
        let (round, oid) = (step / 100, objects[step % 100]);
        if round % 2 == 0 {
            de.add_tag(oid, seen, SYNC).unwrap();
        } else {
            de.remove_tag(oid, seen, SYNC).unwrap();
        }
        if step % 500 == 499 && step < 9_500 {
            de.checkpoint().unwrap();
        }
    }
    assert!(de.wal.next_lsn() >> 16 > 10_000);
    assert!(de.wal.live_bucket_count() >= 2, "the uncommitted tail spans buckets");
    let tagged: Vec<bool> = objects.iter().map(|&oid| de.engine.terms.has(seen, oid)).collect();
    assert_eq!(tagged.iter().filter(|&&is_tagged| is_tagged).count(), 50);
    let object_count = de.engine.object_total();
    drop(de); // no commit: the last 550 mutations exist only in the journal

    let de = open_on_memory(&device);
    assert_eq!(de.engine.object_total(), object_count);
    let seen = de.engine.resolve_tag_name("seen").unwrap();
    for (&oid, &is_tagged) in objects.iter().zip(&tagged) {
        assert_eq!(de.engine.terms.has(seen, oid), is_tagged, "{oid:?}");
        assert_eq!(de.engine.assertions(oid).len(), is_tagged as usize, "{oid:?}");
    }
}

#[test]
fn r1b2_forward_tag_range_persist_across_commit_drop_open() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);

    let mut de = DiskEngine::create(cfg).unwrap();

    // Tag mutations exercise tag terms + forward_index; set_attr exercises
    // the term dictionary + forward_index.
    let watched = de.engine.register_tag("watched");
    let year = de.engine.register_tag("year");
    let oid1 = de.create_object(SYNC).unwrap();
    let oid2 = de.create_object(SYNC).unwrap();
    de.add_tag(oid1, watched, SYNC).unwrap();
    de.add_tag(oid2, watched, SYNC).unwrap();
    de.set_attr(oid1, year, Value::Int(2024), SYNC).unwrap();
    de.set_attr(oid2, year, Value::Int(2025), SYNC).unwrap();

    let pre_forward = de.engine.forward_index.count();
    let pre_tags = de.engine.terms.tags_total();
    let pre_terms = de.engine.terms.terms_total();
    de.checkpoint().unwrap();
    drop(de);

    let de2 = DiskEngine::open(&cfg_path).unwrap();
    // Forward index round-trip.
    assert_eq!(de2.engine.forward_index.count(), pre_forward);
    assert_eq!(de2.engine.assertions(oid1).len(), 2);
    assert_eq!(de2.engine.assertions(oid2).len(), 2);

    // Tag index round-trip.
    assert_eq!(de2.engine.terms.tags_total(), pre_tags);
    let watched2 = de2.engine.resolve_tag_name("watched").unwrap();
    assert!(de2.engine.terms.has(watched2, oid1));
    assert!(de2.engine.terms.has(watched2, oid2));

    // Term dictionary round-trip — half-open scan.
    assert_eq!(de2.engine.terms.terms_total(), pre_terms);
    let year2 = de2.engine.resolve_tag_name("year").unwrap();
    let scan = de2
        .engine
        .terms
        .within(year2, Bound::Included(&Value::Int(2024)), Bound::Excluded(&Value::Int(2026)));
    assert_eq!(scan.len(), 2);
}

#[test]
fn all_five_migrated_indices_round_trip_together() {
    // ChunkIndex + KvIndex + ForwardIndex + TagIndex + RangeIndex —
    // commit, drop, re-open; every one of them must survive.
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);
    let mut de = DiskEngine::create(cfg).unwrap();

    // ChunkIndex (private mutation surface).
    let blob_ref = mimisbrunnr_storage::BlobRef::new(0, 4242, 0, 4096);
    de.engine.chunk_index.insert_or_bump([0xc1u8; 32], blob_ref, 4096);

    // ForwardIndex / TagIndex / KvIndex / RangeIndex via the public surface.
    let red = de.engine.register_tag("red");
    let year = de.engine.register_tag("year");
    let oid = de.create_object(SYNC).unwrap();
    de.add_tag(oid, red, SYNC).unwrap();
    de.set_attr(oid, year, Value::Int(2026), SYNC).unwrap();
    de.checkpoint().unwrap();
    drop(de);

    let de2 = DiskEngine::open(&cfg_path).unwrap();
    // Chunk.
    assert_eq!(de2.engine.chunk_index.chunk_count(), 1);
    // Forward.
    let asserts = de2.engine.assertions(oid);
    assert!(asserts.iter().any(|(a, _)| matches!(a, Assertion::Tag(_))));
    assert!(
        asserts
            .iter()
            .any(|(a, _)| matches!(a, Assertion::Attr { .. }))
    );
    // Tag.
    let red2 = de2.engine.resolve_tag_name("red").unwrap();
    assert!(de2.engine.terms.has(red2, oid));
    // Term dictionary: equality and range.
    let year2 = de2.engine.resolve_tag_name("year").unwrap();
    assert_eq!(de2.engine.terms.values_for(year2, &Value::Int(2026)).len(), 1);
    let bm = de2
        .engine
        .terms
        .within(year2, Bound::Included(&Value::Int(2025)), Bound::Excluded(&Value::Int(2027)));
    assert_eq!(bm.len(), 1);
}

#[test]
fn migrated_indices_persist_across_commit_drop_open() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);

    let mut de = DiskEngine::create(cfg).unwrap();
    // ChunkIndex inserts go through the in-memory engine directly — no
    // public DiskEngine surface for them yet, but the persistence
    // round-trip must still cover them.
    let blob_ref = mimisbrunnr_storage::BlobRef::new(0, 1234, 0, 4096);
    de.engine.chunk_index.insert_or_bump([0xa1u8; 32], blob_ref, 4096);
    de.engine.chunk_index.insert_or_bump([0xa1u8; 32], blob_ref, 4096); // ref_count = 2
    de.engine.chunk_index.insert_or_bump([0xb2u8; 32], blob_ref, 4096);

    // KvIndex inserts go through the public set_attr path.
    let key = de.engine.register_tag("yr");
    let oid = de.create_object(SYNC).unwrap();
    de.set_attr(oid, key, Value::Int(2026), SYNC).unwrap();
    de.checkpoint().unwrap();
    drop(de);

    let de2 = DiskEngine::open(&cfg_path).unwrap();
    // ChunkIndex round-trip.
    assert_eq!(de2.engine.chunk_index.chunk_count(), 2);
    assert_eq!(de2.engine.chunk_index.ref_count(&[0xa1u8; 32]), 2);
    assert_eq!(de2.engine.chunk_index.ref_count(&[0xb2u8; 32]), 1);

    // Term dictionary round-trip via set_attr.
    let key2 = de2.engine.resolve_tag_name("yr").unwrap();
    let bm = de2.engine.terms.values_for(key2, &Value::Int(2026));
    assert_eq!(bm.len(), 1);
}

// ----------------------------------------------------------------------
// Per-region object table / backpointer table
// ----------------------------------------------------------------------

#[test]
fn fresh_pool_open_before_first_commit_sees_empty_r1b3_tables() {
    // Every region (including the object / location / backpointer tables plus the two
    // allocation ones) is zero-filled at format time, so an `open` against
    // a freshly-created pool must succeed and see empty
    // object/location/backpointer/bucket-alloc/freespace-LRU states.
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);
    {
        let _de = DiskEngine::create(cfg).unwrap();
        // Drop without committing.
    }
    let de = DiskEngine::open(&cfg_path).unwrap();
    assert_eq!(de.engine.object_total(), 0);
    assert_eq!(de.engine.backpointer_table.len(), 0);
    // Create's own checkpoint allocated the trees' buckets, its alloc table's among them.
    assert!(primary_alloc(&de).iter().all(|(_, entry)| entry.kind().unwrap() == mimisbrunnr_storage::BucketKind::Node));
    assert_alloc_tables_hold_every_committed_region(&de, "a fresh pool");
}

#[test]
fn r1b3_object_table_persists_across_commit_drop_open() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);

    let mut de = DiskEngine::create(cfg).unwrap();
    let watched = de.engine.register_tag("watched");
    let oid1 = de.create_object(SYNC).unwrap();
    let oid2 = de.create_object(SYNC).unwrap();
    de.add_tag(oid1, watched, SYNC).unwrap();
    de.add_tag(oid2, watched, SYNC).unwrap();

    let pre_objects = de.engine.object_total();
    assert_eq!(pre_objects, 2);
    let records: Vec<_> = [oid1, oid2].map(|oid| de.engine.record(oid).unwrap()).into();
    de.checkpoint().unwrap();
    drop(de);

    let de2 = DiskEngine::open(&cfg_path).unwrap();
    assert_eq!(de2.engine.object_total(), pre_objects);
    for (oid, record) in [oid1, oid2].into_iter().zip(records) {
        assert_eq!(de2.engine.record(oid), Some(record));
    }
}

#[test]
fn tagging_leaves_the_record_untouched_while_the_forward_entry_times_the_change() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);
    let mut de = DiskEngine::create(cfg).unwrap();
    let oid = de.create_object(SYNC).unwrap();
    de.checkpoint().unwrap();
    let record = de.engine.record(oid).unwrap();
    assert!(!de.engine.object_table.is_dirty());

    for index in 0..20 {
        let tag = de.engine.register_tag(&format!("tag-{index}"));
        de.add_tag(oid, tag, SYNC).unwrap();
    }
    for index in 0..5 {
        let key = de.engine.register_tag(&format!("key-{index}"));
        de.set_attr(oid, key, Value::Int(index), SYNC).unwrap();
    }
    assert!(!de.engine.object_table.is_dirty(), "the record leaf is not dirtied by tagging");
    assert_eq!(de.engine.record(oid), Some(record));
    assert!(de.engine.forward_index.entry_of(oid).unwrap().modified_ns > record.modified_ns);
    de.checkpoint().unwrap();
    drop(de);

    let de = DiskEngine::open(&cfg_path).unwrap();
    assert_eq!(de.engine.record(oid), Some(record));
    assert_eq!(de.engine.assertions(oid).len(), 25);
}

#[test]
fn forty_bytes_are_stored_inline_and_forty_one_move_out_of_the_record() {
    use mimisbrunnr_meta::ContentKind;
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);
    let mut de = DiskEngine::create(cfg).unwrap();
    let oid = de.create_object(SYNC).unwrap();
    let small = [0x42u8; 40];
    de.write_blob(oid, &small, SYNC).unwrap();
    let kind = |de: &DiskEngine| de.engine.record(oid).unwrap().content_kind().unwrap();
    assert_eq!(kind(&de), ContentKind::Inline);
    assert!(de.engine.backpointer_table.is_empty(), "no blob space, no backpointer");
    assert_eq!(de.read_blob(oid).unwrap().as_deref(), Some(&small[..]));
    drop(de); // journaled only: replay puts the bytes back in the record

    let mut de = DiskEngine::open(&cfg_path).unwrap();
    assert_eq!(kind(&de), ContentKind::Inline);
    assert_eq!(de.read_blob(oid).unwrap().as_deref(), Some(&small[..]));
    let larger = [0x43u8; 41];
    de.write_blob(oid, &larger, SYNC).unwrap();
    assert_eq!(kind(&de), ContentKind::Extent);
    assert_eq!(de.read_blob(oid).unwrap().as_deref(), Some(&larger[..]));
    de.checkpoint().unwrap();
    drop(de);

    let de = DiskEngine::open(&cfg_path).unwrap();
    assert_eq!(kind(&de), ContentKind::Extent);
    assert_eq!(de.read_blob(oid).unwrap().as_deref(), Some(&larger[..]));
}

/// In memory only: a tag record cannot hold an encryption policy yet (TODO(ENCRYPTION6)), so
/// the policy is set on the installed tag, and the disk engine's write and tag paths are
/// exercised end to end there.
#[test]
fn an_encrypting_policy_keeps_content_out_of_the_record_and_moves_inline_content_out() {
    use mimisbrunnr_meta::ContentKind;
    let mut e = Engine::new(1);
    let secrets = "[module]\nid = \"secrets\"\nversion = \"1.0.0\"\nname = \"Secrets\"\n\n[[tags]]\nname = \"secret\"\n";
    e.install_ontology_module(parse(secrets).unwrap()).unwrap();
    let secret = e.resolve_tag_name("secret").unwrap();
    e.ontology.tags.get_mut(&secret).unwrap().storage =
        Some(mimisbrunnr_types::StoragePolicy { encryption: Some(mimisbrunnr_types::EncryptionMode::Xts), ..Default::default() });
    let oid = e.create_object().unwrap();
    let content = [0x30u8; 30];
    let content_hash = e.write_inline(oid, &content).unwrap();
    let written_ns = e.record(oid).unwrap().modified_ns;
    assert!(!e.policy_encrypts(oid).unwrap());
    assert_eq!(e.inline_content_to_move_out(oid).unwrap(), None, "no policy, nothing moves");

    e.add_tag(oid, secret).unwrap();
    assert!(e.policy_encrypts(oid).unwrap(), "the tag's policy sets an encryption mode");
    assert_eq!(e.inline_content_to_move_out(oid).unwrap().as_deref(), Some(&content[..]));
    // The entry the disk engine journals with the tag's.
    let moved = OpKind::WriteBlob { oid, content_hash, size: 30, extent_sum: 0, replicas: Default::default() };
    let (kind, payload) = project_op(&moved, 0).encode().unwrap();
    replay_wal_op(&mut e, kind, &payload, 1, written_ns + 1).unwrap();
    let record = e.record(oid).unwrap();
    assert_eq!((record.content_kind().unwrap(), record.length), (ContentKind::Extent, 30));
    assert_eq!(record.modified_ns, written_ns, "the content is the same");
    assert_eq!(e.inline_content_to_move_out(oid).unwrap(), None, "moved once");
}

/// The sectors of `oid`'s one extent, read past the block cache.
fn bytes_on_device(de: &DiskEngine, oid: ObjectId) -> Vec<u8> {
    let record = de.engine.record(oid).unwrap();
    let extent = record.extent().unwrap();
    assert_eq!(record.replica_count, 1);
    let mut bytes = vec![0; record.stored_length.next_multiple_of(4096) as usize];
    let replica = extent.replicas[0];
    let offset = (u64::from(replica.bucket_no) << de.superblock.bucket_size_log2) + u64::from(replica.sector_offset) * 4096;
    de.primary_device.device().read_at(offset, &mut bytes).unwrap();
    bytes
}

/// The data buckets in the primary disk's table (number, generation, live sectors), and every
/// backpointer.
fn data_space(de: &DiskEngine) -> impl PartialEq + std::fmt::Debug + use<> {
    let buckets: Vec<(u32, u32, u32)> = primary_alloc(de)
        .iter()
        .filter(|(_, entry)| entry.kind().unwrap() == mimisbrunnr_storage::BucketKind::Data)
        .map(|(&bucket_no, entry)| (bucket_no, entry.generation, entry.live_sectors()))
        .collect();
    let owners: Vec<_> = de.engine.backpointer_table.iter().map(|(key, value)| (*key, *value)).collect();
    (buckets, owners)
}

#[test]
fn a_write_puts_its_extent_in_a_data_bucket_and_replay_and_reopen_find_it_there() {
    use mimisbrunnr_meta::{BackpointerKey, ContentKind};
    let (setup, device) = small_memory_pool();
    let mut de = create_on_memory(setup, &device);
    let objects: Vec<ObjectId> = (0..3).map(|_| de.create_object(SYNC).unwrap()).collect();
    let contents: Vec<Vec<u8>> = (1..4u8).map(|index| vec![index; usize::from(index) * 3000]).collect();
    for (&oid, content) in objects.iter().zip(&contents) {
        let written = de.write_blob(oid, content, SYNC).unwrap();
        let record = de.engine.record(oid).unwrap();
        assert_eq!((record.content_kind().unwrap(), record.length, record.stored_length), (ContentKind::Extent, written.original_size, written.stored_size));
        assert_eq!(record.content_hash, written.content_hash);
        let sectors = bytes_on_device(&de, oid);
        assert_eq!(sectors[..content.len()], content[..]);
        assert!(sectors[content.len()..].iter().all(|&byte| byte == 0));
        let replica = record.extent().unwrap().replicas[0];
        let key = BackpointerKey::chunk(replica.disk_id, replica.bucket_no, replica.sector_offset, oid.to_u64(), 0);
        let owned = de.engine.backpointer_table.get(&key).unwrap();
        assert_eq!((owned.length_sectors() as usize, owned.bucket_gen as u16), (sectors.len() / 4096, record.extent().unwrap().generations[0]));
        let entry = de.wal.entries_from(device.as_ref(), 0).unwrap().pop().unwrap();
        let WalOp::WriteBlob(journaled) = WalOp::decode(WalOpKind::from_u8(entry.op_kind).unwrap(), &entry.payload).unwrap() else {
            panic!("the write is the newest entry")
        };
        assert_eq!(journaled.extent_sum, mimisbrunnr_storage::checksum64(&sectors));
    }
    let bucket = primary_alloc(&de).get(de.engine.record(objects[0]).unwrap().extent().unwrap().replicas[0].bucket_no).unwrap();
    assert_eq!(bucket.live_sectors(), 1 + 2 + 3, "3 000, 6 000 and 9 000 bytes share it");
    let live = (data_space(&de), objects.iter().map(|&oid| de.engine.record(oid)).collect::<Vec<_>>());
    drop(de);
    let mut de = open_on_memory(&device);
    for context in ["replayed", "checkpointed"] {
        assert_eq!((data_space(&de), objects.iter().map(|&oid| de.engine.record(oid)).collect::<Vec<_>>()), live, "{context}");
        de.checkpoint().unwrap();
        drop(de);
        de = open_on_memory(&device);
    }
}

#[test]
fn content_reads_back_after_a_crash_or_a_checkpoint_and_corruption_or_reuse_is_an_error() {
    use mimisbrunnr_storage::StorageError;
    let (setup, device) = small_memory_pool();
    let mut de = create_on_memory(setup, &device);
    // Each side of the record's 40 bytes, a sector and a bucket; empty and never written.
    let contents: Vec<Vec<u8>> =
        [0usize, 40, 41, 4096, 4097, 1 << 20].iter().map(|&length| (0..length).map(|at| (at * 7 + length) as u8).collect()).collect();
    let objects: Vec<ObjectId> = contents.iter().map(|_| de.create_object(SYNC).unwrap()).collect();
    let unwritten = de.create_object(SYNC).unwrap();
    for (&oid, content) in objects.iter().zip(&contents) {
        de.write_blob(oid, content, SYNC).unwrap();
    }
    let read_all = |de: &DiskEngine| objects.iter().map(|&oid| de.read_blob(oid).unwrap().unwrap()).collect::<Vec<_>>();
    for context in ["written", "replayed", "checkpointed"] {
        assert_eq!(read_all(&de), contents, "{context}");
        assert_eq!(de.read_blob(unwritten).unwrap(), None, "{context}");
        if context == "replayed" {
            de.checkpoint().unwrap();
        }
        drop(de);
        de = open_on_memory(&device);
    }

    let sector = objects[3];
    let replica = de.engine.record(sector).unwrap().extent().unwrap().replicas[0];
    let offset = (u64::from(replica.bucket_no) << 20) + u64::from(replica.sector_offset) * 4096;
    device.write_at(offset + 100, &[0xff]).unwrap();
    assert!(matches!(de.read_blob(sector), Err(EngineError::Transform(mimisbrunnr_transform::TransformError::HashMismatch))));

    let table = de.engine.bucket_alloc.get_mut(&replica.disk_id).unwrap();
    let mut reused = *table.get(replica.bucket_no).unwrap();
    reused.generation += 1;
    table.insert(replica.bucket_no, reused);
    assert!(matches!(de.read_blob(sector), Err(EngineError::Storage(StorageError::StaleBlockRef { expected: 1, actual: 2 }))));
}

#[test]
fn a_rewrite_killed_at_any_write_leaves_the_old_content_or_the_new_whole() {
    use std::sync::atomic::Ordering::SeqCst;
    let mut finished = false;
    let mut kept_old = 0;
    for writes_before_kill in 0.. {
        let (mut de, device, memory, objects) = killable_pool();
        let (old, new) = (vec![1u8; 5000], vec![2u8; 9000]);
        de.write_blob(objects[0], &old, SYNC).unwrap();
        device.writes_left.store(writes_before_kill, SeqCst);
        if de.write_blob(objects[0], &new, SYNC).is_ok() && de.checkpoint().is_ok() {
            finished = true;
        }
        drop(de);
        let content = open_on_memory(&memory).read_blob(objects[0]).unwrap().unwrap();
        assert!(content == new || (content == old && !finished), "{writes_before_kill}");
        kept_old += usize::from(content == old);
        if finished {
            break;
        }
    }
    assert!(kept_old > 0, "killed before the entry");
}

#[test]
fn a_rewritten_extents_bucket_is_reused_only_after_a_checkpoint() {
    let (setup, device) = small_memory_pool();
    let mut de = create_on_memory(setup, &device);
    let oid = de.create_object(SYNC).unwrap();
    let place_of = |de: &DiskEngine| {
        let extent = de.engine.record(oid).unwrap().extent().unwrap();
        (extent.replicas[0].bucket_no, extent.generations[0])
    };
    let kind_of = |de: &DiskEngine, bucket_no: u32| primary_alloc(de).get(bucket_no).unwrap().kind().unwrap();
    let mut buckets = Vec::new();
    for fill in 0..3u8 {
        de.write_blob(oid, &vec![fill; 1 << 20], SYNC).unwrap(); // a whole bucket
        buckets.push(place_of(&de).0);
    }
    assert!(buckets[0] != buckets[1] && buckets[1] != buckets[2] && buckets[0] != buckets[2], "{buckets:?}");
    assert_eq!(de.engine.backpointer_table.len(), 1);
    let emptied = data_space(&de);
    drop(de);

    let mut de = open_on_memory(&device);
    assert_eq!(data_space(&de), emptied, "replay empties the same buckets");
    assert_eq!(kind_of(&de, buckets[0]), mimisbrunnr_storage::BucketKind::Data, "the committed root is older than the rewrite");
    de.checkpoint().unwrap();
    assert_eq!(kind_of(&de, buckets[0]), mimisbrunnr_storage::BucketKind::Free);
    assert_eq!(kind_of(&de, buckets[2]), mimisbrunnr_storage::BucketKind::Data);
    // Shrinking into the record gives the last one back too, and the space is used again.
    de.write_blob(oid, b"small", SYNC).unwrap();
    assert!(de.engine.backpointer_table.is_empty());
    de.checkpoint().unwrap();
    assert_eq!(kind_of(&de, buckets[2]), mimisbrunnr_storage::BucketKind::Free);
    for fill in 0..60u8 {
        de.write_blob(oid, &vec![fill; 1 << 20], SYNC).unwrap();
        de.checkpoint().unwrap();
    }
    assert!(place_of(&de).1 > 1, "a bucket reused has a new generation");
    assert_eq!(bytes_on_device(&de, oid), vec![59; 1 << 20]);
}

#[test]
fn content_longer_than_a_bucket_or_on_a_full_disk_is_refused_and_changes_nothing() {
    use mimisbrunnr_storage::StorageError;
    let (setup, device) = small_memory_pool();
    let mut de = create_on_memory(setup, &device);
    let oid = de.create_object(SYNC).unwrap();
    de.write_blob(oid, &[7; 100], SYNC).unwrap();
    let before = (de.engine.record(oid), data_space(&de));
    assert!(matches!(de.write_blob(oid, &vec![1; (1 << 20) + 1], SYNC), Err(EngineError::NotImplemented(_))));
    assert_eq!((de.engine.record(oid), data_space(&de)), before);
    let ghost = ObjectId::from_parts(1, 999);
    assert!(matches!(de.write_blob(ghost, &[1; 100], SYNC), Err(EngineError::ObjectNotFound(_))));

    let full = loop {
        let before = de.engine.record(oid);
        match de.write_blob(oid, &vec![1; 1 << 20], SYNC) {
            Ok(_) => {}
            Err(error) => {
                assert_eq!(de.engine.record(oid), before);
                break error;
            }
        }
    };
    assert!(matches!(full, EngineError::Storage(StorageError::AllocatorExhausted { .. })), "{full}");
    let record = de.engine.record(oid);
    drop(de);
    assert_eq!(open_on_memory(&device).engine.record(oid), record);
}

#[test]
fn r1b3_backpointer_table_persists_across_commit_drop_open() {
    use mimisbrunnr_meta::{BackpointerKey, BackpointerValue, OwnerKind};

    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);
    let mut de = DiskEngine::create(cfg).unwrap();

    // Engine doesn't drive backpointer mutations yet (ENGINE5); insert a few
    // manually so we can prove the round-trip works end-to-end.
    let entries: Vec<(BackpointerKey, BackpointerValue)> = (0u32..5)
        .map(|i| {
            let k = BackpointerKey::new(0, 100 + i, (i as u16) * 2, OwnerKind::Chunk, [(i as u8); 16]);
            (k, BackpointerValue::new(4, 100 + i).unwrap())
        })
        .collect();
    for (k, v) in &entries {
        de.engine.backpointer_table.insert(*k, *v);
    }
    assert_eq!(de.engine.backpointer_table.len(), 5);

    de.checkpoint().unwrap();
    drop(de);

    let de2 = DiskEngine::open(&cfg_path).unwrap();
    assert_eq!(de2.engine.backpointer_table.len(), 5);
    for (k, v) in &entries {
        let got = de2
            .engine
            .backpointer_table
            .get(k)
            .expect("backpointer missing after round-trip");
        assert_eq!(got, v);
    }
    // Bucket-prefix scan still works.
    let scan: Vec<_> = de2.engine.backpointer_table.range_in_bucket(0, 102).collect();
    assert_eq!(scan.len(), 1);
}

#[test]
fn all_ten_migrated_structures_round_trip_together() {
    use mimisbrunnr_meta::{BackpointerKey, BackpointerValue, OwnerKind};

    // ChunkIndex + KvIndex + ForwardIndex + TagIndex + RangeIndex +
    // ObjectTable + Ontology + Subscriptions +
    // BackpointerTable — commit, drop, re-open; each must survive.
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);
    let mut de = DiskEngine::create(cfg).unwrap();

    // ChunkIndex.
    let blob_ref = mimisbrunnr_storage::BlobRef::new(0, 5050, 0, 4096);
    de.engine.chunk_index.insert_or_bump([0xc7u8; 32], blob_ref, 4096);

    // ObjectTable + ForwardIndex + TagIndex + KvIndex + RangeIndex via
    // the public surface (create_object inserts into object_table; add_tag
    // touches forward + tag; set_attr touches forward + kv + range).
    let red = de.engine.register_tag("red");
    let year = de.engine.register_tag("year");
    let oid = de.create_object(SYNC).unwrap();
    de.add_tag(oid, red, SYNC).unwrap();
    de.set_attr(oid, year, Value::Int(2026), SYNC).unwrap();

    // BackpointerTable (manual insert — engine doesn't drive yet).
    let bk = BackpointerKey::new(0, 7, 0, OwnerKind::Chunk, [9u8; 16]);
    let bv = BackpointerValue::new(1, 7).unwrap();
    de.engine.backpointer_table.insert(bk, bv);

    // Subscriptions: register one so the subscriptions region is non-empty.
    let _sub = de
        .subscribe(
            "watch-red".into(),
            Query::has_tag(red),
            ChangeInterest::ALL,
            Retention::default(),
        )
        .unwrap();

    de.checkpoint().unwrap();
    drop(de);

    let de2 = DiskEngine::open(&cfg_path).unwrap();
    // ChunkIndex.
    assert_eq!(de2.engine.chunk_index.chunk_count(), 1);
    // ObjectTable.
    assert!(de2.engine.record(oid).is_some());
    // ForwardIndex.
    let asserts = de2.engine.assertions(oid);
    assert!(asserts.iter().any(|(a, _)| matches!(a, Assertion::Tag(_))));
    assert!(
        asserts
            .iter()
            .any(|(a, _)| matches!(a, Assertion::Attr { .. }))
    );
    // TagIndex.
    let red2 = de2.engine.resolve_tag_name("red").unwrap();
    assert!(de2.engine.terms.has(red2, oid));
    // Term dictionary: equality and range.
    let year2 = de2.engine.resolve_tag_name("year").unwrap();
    assert_eq!(de2.engine.terms.values_for(year2, &Value::Int(2026)).len(), 1);
    let bm = de2
        .engine
        .terms
        .within(year2, Bound::Included(&Value::Int(2025)), Bound::Excluded(&Value::Int(2027)));
    assert_eq!(bm.len(), 1);
    // BackpointerTable.
    assert_eq!(de2.engine.backpointer_table.len(), 1);
    assert!(de2.engine.backpointer_table.get(&bk).is_some());
    // Ontology + Subscriptions: both seeded above; resolve_tag_name above
    // already confirmed ontology, and the subscription count must be 1.
    assert_eq!(de2.engine.subscriptions.subscriptions.len(), 1);
}

// ----------------------------------------------------------------------
// Bucket alloc table + freespace LRU
// ----------------------------------------------------------------------

#[test]
fn r1b4_bucket_alloc_table_persists_across_commit_drop_open() {
    use mimisbrunnr_storage::{BUCKET_FLAG_NEEDS_DISCARD, BucketAllocEntry, BucketKind};

    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);
    let mut de = DiskEngine::create(cfg).unwrap();

    // Injected directly, below the first bucket trees are placed in, to prove the round-trip.
    let entries: Vec<(u32, BucketAllocEntry)> = (0u32..5)
        .map(|i| {
            let flags = if i % 4 == 0 { BUCKET_FLAG_NEEDS_DISCARD } else { 0 };
            (i, BucketAllocEntry::new(i + 1, BucketKind::Data, flags, i & 0xff))
        })
        .collect();
    let table = de.engine.bucket_alloc.get_mut(&0).unwrap();
    for (k, v) in &entries {
        table.insert(*k, *v);
    }
    table.insert(31, BucketAllocEntry::new(42, BucketKind::Bad, 0, 17)); // the 32 MiB disk's last bucket
    de.checkpoint().unwrap();
    // The injected entries and the buckets the checkpoint allocated for the trees.
    let pre_len = primary_alloc(&de).len();
    assert!(pre_len > 6);
    drop(de);

    let de2 = DiskEngine::open(&cfg_path).unwrap();
    assert_eq!(primary_alloc(&de2).len(), pre_len);
    for (k, v) in &entries {
        let got = primary_alloc(&de2).get(*k).expect("bucket missing after round-trip");
        assert_eq!(got, v);
    }
    let bad = primary_alloc(&de2).get(31).expect("bad bucket missing");
    assert_eq!(bad.kind().unwrap(), BucketKind::Bad);
    assert_eq!(bad.live_sectors(), 17);
}

#[test]
fn a_committed_root_slot_whose_bucket_generation_moved_on_fails_the_mount_with_stale_block_ref() {
    use mimisbrunnr_storage::{BtreeKind, BucketAllocTable, StorageError, region::PlacedNode};
    let (setup, device) = small_memory_pool();
    let mut de = create_on_memory(setup, &device);
    de.create_object(SYNC).unwrap();
    de.checkpoint().unwrap();
    let slot = de.committed_root().first_copy(BtreeKind::ObjectRoots);
    assert!(!slot.is_null());
    let (_, descriptor) = de.pool.descriptors().iter().find(|(disk_id, _)| *disk_id == de.superblock.disk_id).unwrap();
    let table_root = descriptor.buckets_root.clone().unwrap();
    let bucket_size_log2 = de.superblock.bucket_size_log2;
    let table_offset = table_root.copies()[0].byte_offset(bucket_size_log2);
    let bucket_count = descriptor.bucket_count;
    drop(de);
    open_on_memory(&device); // the untampered pool mounts

    // The slot's bucket reused since: its generation one past the slot's.
    let mut table = BucketAllocTable::load_from_tree(|_| Ok((&device, bucket_size_log2)), &table_root, bucket_count).unwrap();
    assert_eq!(table.tree_regions().len(), 1, "a small pool's table is one leaf");
    let mut entry = *table.get(slot.bucket_no).unwrap();
    entry.generation += 1;
    table.insert(slot.bucket_no, entry);
    let mut over_the_root = |_: &_| Ok(PlacedNode { offset: table_offset, created_lsn: 1, block_ref: table_root.copies()[0] });
    table.write_to_tree(&device, &mut over_the_root).unwrap();
    let mounted = DiskEngine::open_on(PoolManager::open_with(&[DeviceSpec::whole("memory0")], |_| Ok(device.clone())).unwrap());
    let expected = slot.generation;
    let error = mounted.err().expect("the mount fails");
    // Other trees' nodes share the bucket, and the first of them read fails the mount.
    let storage_error = match &error {
        EngineError::Storage(error)
        | EngineError::Index(mimisbrunnr_index::IndexError::Storage(error))
        | EngineError::Meta(mimisbrunnr_meta::MetaError::Storage(error)) => error,
        _ => panic!("{error:?}"),
    };
    assert!(
        matches!(storage_error, StorageError::StaleBlockRef { expected: e, actual: a } if *e == expected && *a == expected + 1),
        "{error:?}"
    );
}

fn many_objects(de: &mut DiskEngine) -> Vec<ObjectId> {
    (0..100).map(|_| de.create_object(Durability::Buffered { max_delay: std::time::Duration::from_secs(60) }).unwrap()).collect()
}

/// Give 100 objects 25 distinct texts each under `key`, starting with `prefix`: enough term
/// records to fill several leaves of the term table and the dictionary.
fn set_many_texts(de: &mut DiskEngine, objects: &[ObjectId], key: TagId, prefix: &str) {
    let buffered = Durability::Buffered { max_delay: std::time::Duration::from_secs(60) };
    for (object, oid) in objects.iter().enumerate() {
        for index in 0..25 {
            de.set_attr(*oid, key, Value::Text(many_text(prefix, object, index)), buffered).unwrap();
        }
    }
}

fn many_text(prefix: &str, object: usize, index: usize) -> String {
    format!("{prefix}{object:03}-{index:02}-{}", "x".repeat(70))
}

fn assert_many_texts(de: &DiskEngine, key: TagId, prefix: &str) {
    for object in 0..100 {
        for index in 0..25 {
            let text = many_text(prefix, object, index);
            assert_eq!(de.engine.terms.values_for(key, &Value::Text(text.clone())).len(), 1, "{text}");
        }
    }
}

/// The bytes counted live in a pool without data beyond the regions its trees reach.
fn unreached_live_bytes(de: &DiskEngine) -> u64 {
    let engine = &de.engine;
    let journaled = [
        engine.object_table.regions(),
        engine.terms.dictionary_regions(),
        engine.terms.table_regions(),
        engine.terms.postings_regions(),
        engine.forward_index.regions(),
        engine.sequences.regions(),
        engine.chunk_index.regions(),
        engine.subscriptions.regions(),
    ];
    let trees: Vec<_> = journaled.into_iter().flatten().collect();
    let nodes: usize = trees.iter().map(|tree| tree.nodes.len()).sum();
    let one_region_trees = de.committed_root().entries().len() - trees.len();
    let regions = nodes + one_region_trees + primary_alloc(de).tree_regions().len();
    primary_alloc(de).live_bytes().checked_sub(regions as u64 * 256 * 1024).expect("every reached region is live")
}

#[test]
fn split_trees_survive_a_crash_between_compaction_and_checkpoint_and_free_what_they_leave() {
    use mimisbrunnr_storage::BtreeKind;
    let (setup, device) = small_memory_pool();
    let mut de = create_on_memory(setup, &device);
    let key = de.engine.register_tag("note");
    let objects = many_objects(&mut de);
    set_many_texts(&mut de, &objects, key, "m");
    de.checkpoint().unwrap();
    assert!(de.engine.terms.table_regions().unwrap().nodes.len() > 2, "leaves under a root");
    assert_eq!(unreached_live_bytes(&de), 0);

    // Keys below every earlier one, compacted into new regions no committed root reaches.
    set_many_texts(&mut de, &objects, key, "a");
    de.commit().unwrap();
    let committed = de.committed_root().clone();
    de.save_index_state().unwrap();
    for (kind, tree) in
        [(BtreeKind::TermTable, de.engine.terms.table_regions()), (BtreeKind::TermDictionary, de.engine.terms.dictionary_regions())]
    {
        assert_ne!(committed.get(kind), Some(&tree.unwrap().root), "{kind:?} moved");
    }
    drop(de);

    let mut de = open_on_memory(&device);
    assert_eq!(de.committed_root().get(BtreeKind::TermTable), committed.get(BtreeKind::TermTable));
    assert_many_texts(&de, key, "m");
    assert_many_texts(&de, key, "a");

    // The checkpoint reaches the moved nodes and frees the ones they replaced. What the first
    // checkpoint freed after writing its table leaked in the crash. TODO(ALLOCATION10)
    let leaked = unreached_live_bytes(&de);
    de.checkpoint().unwrap();
    assert_ne!(de.committed_root().get(BtreeKind::TermTable), committed.get(BtreeKind::TermTable));
    assert_eq!(unreached_live_bytes(&de), leaked);
    drop(de);
    let de = open_on_memory(&device);
    assert_many_texts(&de, key, "m");
    assert_many_texts(&de, key, "a");
}

#[test]
fn forty_overflowing_forward_entries_survive_a_checkpoint_and_reopen() {
    let (setup, device) = small_memory_pool();
    let mut de = create_on_memory(setup, &device);
    let objects: Vec<ObjectId> = (0..40).map(|_| de.create_object(SYNC).unwrap()).collect();
    for oid in &objects {
        // Ids this far apart take eight bytes each: over 4 KiB of them.
        for term in 0..600u64 {
            de.engine.forward_index.add_term(*oid, (1 << 40) + (term << 33), 1).unwrap();
        }
    }
    de.checkpoint().unwrap();
    assert_eq!(unreached_live_bytes(&de), 40 * 256 * 1024, "one live chain region each");
    let entries = |de: &DiskEngine| -> Vec<_> {
        objects.iter().map(|oid| de.engine.forward_index.entry(*oid).unwrap().unwrap().into_owned()).collect()
    };
    let live = entries(&de);
    drop(de);
    assert_eq!(entries(&open_on_memory(&device)), live);
}

#[test]
fn changes_buffered_in_one_jset_replay_with_the_times_they_had() {
    let buffered = Durability::Buffered { max_delay: std::time::Duration::from_secs(60) };
    let (setup, device) = small_memory_pool();
    let mut de = create_on_memory(setup, &device);
    let number = de.engine.register_tag("number");
    let objects: Vec<ObjectId> = (0..4).map(|_| de.create_object(SYNC).unwrap()).collect();
    de.checkpoint().unwrap();
    let jset = de.wal.next_lsn() >> 16;
    for (index, &oid) in objects.iter().enumerate() {
        // A new tag each time: its record is journaled beside the change that uses it.
        let tag = de.engine.register_tag(&format!("tag{index}"));
        de.add_tag(oid, tag, buffered).unwrap();
        de.set_attr(oid, number, Value::Int(index as i64), buffered).unwrap();
        // Inline: an extent is synced, and its entry with it.
        de.write_blob(oid, &[index as u8; 8], buffered).unwrap();
    }
    assert_eq!(de.wal.next_lsn() >> 16, jset, "all in one open jset");
    let times = |de: &DiskEngine| -> Vec<(i64, i64)> {
        let entry_time = |oid: ObjectId| de.engine.forward_index.entry(oid).unwrap().unwrap().modified_ns;
        objects.iter().map(|&oid| (de.engine.object_table.get(oid.to_u64()).unwrap().unwrap().modified_ns, entry_time(oid))).collect()
    };
    let live = times(&de);
    assert!(live.is_sorted_by(|earlier, later| earlier.0 < later.0 && earlier.1 < later.1), "{live:?}");
    de.commit().unwrap();
    drop(de);
    assert_eq!(times(&open_on_memory(&device)), live);
}

#[test]
fn an_overflow_chain_flushed_before_a_crash_is_replayed_and_freed_once_replaced() {
    use mimisbrunnr_engine::IndexNode;
    let buffered = Durability::Buffered { max_delay: std::time::Duration::from_secs(60) };
    let (setup, device) = small_memory_pool();
    let mut de = create_on_memory(setup, &device);
    let number = de.engine.register_tag("number");
    let oid = de.create_object(SYNC).unwrap();
    de.set_attr(oid, number, Value::Int(-1), SYNC).unwrap();
    de.checkpoint().unwrap();
    let checkpoint_lsn = de.wal.last_checkpoint_lsn();
    // Two bytes a term: just over 4 KiB of them.
    for value in 0..2060 {
        de.set_attr(oid, number, Value::Int(value), buffered).unwrap();
    }
    de.flush_node(IndexNode::Forward).unwrap();
    assert_eq!(de.wal.last_checkpoint_lsn(), checkpoint_lsn, "a new chain needs no checkpoint");
    assert_eq!(de.engine.forward_index.new_chain_regions().count(), 1);
    let entry = |de: &DiskEngine| de.engine.forward_index.entry(oid).unwrap().unwrap().into_owned();
    let live = entry(&de);
    drop(de);

    let mut de = open_on_memory(&device);
    assert_eq!(entry(&de), live, "replayed");
    // What the first checkpoint freed after writing its table leaked in the crash.
    // TODO(ALLOCATION10)
    let leaked = unreached_live_bytes(&de);
    de.checkpoint().unwrap();
    assert_eq!(unreached_live_bytes(&de), leaked + 256 * 1024, "the chain counts as live");
    de.set_attr(oid, number, Value::Int(2060), SYNC).unwrap();
    de.checkpoint().unwrap();
    assert_eq!(unreached_live_bytes(&de), leaked + 256 * 1024, "the replaced chain does not");
    for value in 0..20 {
        de.remove_attr(oid, number, &Value::Int(value), buffered).unwrap();
    }
    de.checkpoint().unwrap();
    assert_eq!(unreached_live_bytes(&de), leaked, "an inline entry has none");
}

#[test]
fn many_small_checkpoints_keep_every_node_at_most_four_runs_and_free_what_compaction_leaves() {
    use mimisbrunnr_storage::{BtreeKind, region::Region};
    let (setup, device) = small_memory_pool();
    let mut de = create_on_memory(setup, &device);
    let key = de.engine.register_tag("note");
    // Enough objects sharing a value for its postings to lie in the postings tree.
    let objects: Vec<ObjectId> = (0..8).map(|_| de.create_object(SYNC).unwrap()).collect();
    de.checkpoint().unwrap();
    let mut roots = std::collections::BTreeSet::new();
    for round in 0..12 {
        de.engine.register_tag(&format!("tag{round}"));
        for oid in &objects {
            de.set_attr(*oid, key, Value::Text(format!("text {round}")), SYNC).unwrap();
        }
        de.checkpoint().unwrap();
        for kind in [BtreeKind::TermDictionary, BtreeKind::TermTable, BtreeKind::Postings, BtreeKind::Forward, BtreeKind::Ontology] {
            let offset = de.committed_root().get(kind).unwrap().copies()[0].byte_offset(20);
            let region = Region::open(&device, offset, kind).unwrap();
            assert!(region.run_count() <= 4, "{kind:?} holds {} runs after round {round}", region.run_count());
            if kind == BtreeKind::Forward {
                roots.insert(offset);
            }
        }
        assert_eq!(unreached_live_bytes(&de), 0, "round {round}");
    }
    assert!(roots.len() > 1, "the forward index compacted");
    drop(de);
    let de = open_on_memory(&device);
    for round in 0..12 {
        assert_eq!(de.engine.terms.values_for(key, &Value::Text(format!("text {round}"))).len(), 8, "text {round}");
    }
}

#[test]
fn a_child_pointer_with_a_tampered_generation_fails_the_mount_with_stale_block_ref() {
    use mimisbrunnr_storage::{
        BtreeKind, NodePtr, StorageError,
        region::{Region, RegionParams, RunEntry},
    };
    let (setup, device) = small_memory_pool();
    let mut de = create_on_memory(setup, &device);
    let key = de.engine.register_tag("note");
    let objects = many_objects(&mut de);
    set_many_texts(&mut de, &objects, key, "m");
    de.checkpoint().unwrap();
    let root_ref = de.committed_root().first_copy(BtreeKind::TermTable);
    let offset = root_ref.byte_offset(de.superblock.bucket_size_log2);
    drop(de);
    open_on_memory(&device); // the untampered pool mounts

    let root = Region::open(&device, offset, BtreeKind::TermTable).unwrap();
    let mut children: Vec<(u64, Vec<u8>)> =
        root.entries::<_, u64>(&device).unwrap().into_iter().map(|(key, pointer)| (key, pointer.to_vec())).collect();
    let mut child = NodePtr::decode(&children[1].1, 1).unwrap().copies()[0];
    let resident = child.generation;
    child.generation += 1;
    children[1].1 = NodePtr::new(&[child]).unwrap().to_bytes();
    let header = root.header();
    let params = RegionParams {
        kind: BtreeKind::TermTable,
        level: header.level,
        region_size_log2: header.region_size_log2,
        node_seq: header.node_seq + 1,
        created_lsn: header.created_lsn,
    };
    let run: Vec<(u64, RunEntry<'_>)> = children.iter().map(|(key, pointer)| (*key, RunEntry::Value(pointer))).collect();
    Region::create(&device, offset, params, &[]).unwrap().append_entries(&device, 0, &run).unwrap();

    let mounted = DiskEngine::open_on(PoolManager::open_with(&[DeviceSpec::whole("memory0")], |_| Ok(device.clone())).unwrap());
    let error = mounted.err().unwrap();
    let stale = match &error {
        EngineError::Storage(error) => Some(error),
        EngineError::Index(mimisbrunnr_index::IndexError::Storage(error)) => Some(error),
        _ => None,
    };
    assert!(
        matches!(stale, Some(StorageError::StaleBlockRef { expected, actual }) if *expected == resident + 1 && *actual == resident),
        "{error:?}"
    );
}

#[test]
fn a_kill_at_any_write_of_a_flush_or_checkpoint_loses_nothing_journaled() {
    use mimisbrunnr_engine::IndexNode;
    type Flush = fn(&mut DiskEngine) -> Result<(), EngineError>;
    let flushes: [(&str, Flush); 3] = [
        ("forward index alone", |de| de.flush_node(IndexNode::Forward).map(drop)),
        ("terms alone", |de| de.flush_node(IndexNode::Terms).map(drop)),
        ("checkpoint", DiskEngine::checkpoint),
    ];
    for (name, flush) in flushes {
        for writes_before_kill in 0.. {
            let context = format!("{name} killed after {writes_before_kill} writes");
            let (mut de, device, memory, _) = killable_pool();
            let (seen, year) = (de.engine.resolve_tag_name("seen").unwrap(), de.engine.register_tag("year"));
            // `seen` keeps its members in the postings tree, `rare` moves out of it below.
            let rare = de.engine.register_tag("rare");
            let mut objects: Vec<ObjectId> = (0..10).map(|_| de.create_object(SYNC).unwrap()).collect();
            for (index, oid) in objects.iter().enumerate() {
                de.add_tag(*oid, seen, SYNC).unwrap();
                de.set_attr(*oid, year, Value::Int(index as i64 % 2), SYNC).unwrap();
                if index < 5 {
                    de.add_tag(*oid, rare, SYNC).unwrap();
                }
            }
            de.checkpoint().unwrap();

            let created = de.create_object(SYNC).unwrap();
            de.add_tag(created, seen, SYNC).unwrap();
            de.set_attr(created, year, Value::Int(7), SYNC).unwrap();
            de.set_attr(objects[0], year, Value::Int(8), SYNC).unwrap();
            for oid in &objects[..3] {
                de.remove_tag(*oid, rare, SYNC).unwrap();
            }
            let late = de.engine.register_tag("late");
            de.add_tag(objects[4], late, SYNC).unwrap();
            de.delete_object(objects[9], SYNC).unwrap();
            objects.push(created);

            let contents = |de: &DiskEngine| {
                let tagged = |tag| de.engine.query_full(&Query::has_tag(tag)).unwrap();
                let years: Vec<_> = (0..9).map(|number| de.engine.terms.lookup(year, &Value::Int(number)).unwrap()).collect();
                let entries: Vec<_> = objects.iter().map(|oid| de.engine.forward_index.entry(*oid).unwrap().map(|entry| entry.into_owned())).collect();
                let created: Vec<_> = objects.iter().map(|oid| de.engine.record(*oid).unwrap().created_ns).collect();
                let late_name = de.engine.resolve_tag_name("late");
                (tagged(seen), tagged(rare), tagged(late), years, entries, created, late_name, de.engine.terms.next_term_id())
            };
            let live = contents(&de);
            device.writes_left.store(writes_before_kill, std::sync::atomic::Ordering::SeqCst);
            let finished = flush(&mut de).is_ok();
            drop(de);

            let mut de = open_on_memory(&memory);
            assert_eq!(contents(&de), live, "{context}");
            // A second crash, once every tree and the blob are written and no root names them.
            de.save_index_state().unwrap();
            drop(de);
            let mut de = open_on_memory(&memory);
            assert_eq!(contents(&de), live, "{context}, then a crash before the next root");
            // The next root takes in no run left out at mount.
            de.remove_attr(created, year, &Value::Int(7), SYNC).unwrap();
            de.set_attr(created, year, Value::Int(7), SYNC).unwrap();
            de.checkpoint().unwrap();
            let after = contents(&de);
            assert_eq!((&after.0, &after.1, &after.3), (&live.0, &live.1, &live.3), "{context}");
            drop(de);
            assert_eq!(contents(&open_on_memory(&memory)), after, "{context}, checkpointed");
            if finished {
                assert!(writes_before_kill > 0, "{context}");
                break;
            }
        }
    }
}

#[test]
fn a_journal_entry_that_does_not_apply_fails_the_mount() {
    use mimisbrunnr_journal::BucketGenBump;
    use mimisbrunnr_storage::StorageError;
    let (setup, device) = small_memory_pool();
    let mut de = create_on_memory(setup, &device);
    de.create_object(SYNC).unwrap();
    let unknown = WalOp::BucketGenBump(BucketGenBump { disk_id: de.superblock.disk_id, bucket_no: 30, new_generation: 9 });
    de.wal.append(device.as_ref(), &unknown, mimisbrunnr_types::HybridTimestamp::zero()).unwrap();
    drop(de);
    let mounted = DiskEngine::open_on(PoolManager::open_with(&[DeviceSpec::whole("memory0")], |_| Ok(device.clone())).unwrap());
    assert!(
        matches!(mounted, Err(EngineError::Storage(StorageError::UnknownBucket { bucket_no: 30 }))),
        "{:?}",
        mounted.err()
    );
}

#[test]
fn bucket_alloc_and_gen_bump_replay_maintain_the_resident_generations() {
    use mimisbrunnr_journal::{BucketAlloc, BucketGenBump};
    use mimisbrunnr_storage::{BlockRef, BucketKind, StorageError};
    let mut engine = Engine::new(1);
    let mut lsn = 0;
    let mut replay = |engine: &mut Engine, op: WalOp| {
        lsn += 1;
        let (kind, payload) = op.encode().unwrap();
        replay_wal_op(engine, kind, &payload, lsn, 0)
    };
    let alloc = |kind: BucketKind, generation| WalOp::BucketAlloc(BucketAlloc { disk_id: 2, bucket_no: 7, kind: kind as u8, generation });

    replay(&mut engine, alloc(BucketKind::Data, 5)).unwrap();
    engine.bucket_alloc[&2].check(&BlockRef::new(2, 7, 0, 5)).unwrap();

    replay(&mut engine, WalOp::BucketGenBump(BucketGenBump { disk_id: 2, bucket_no: 7, new_generation: 6 })).unwrap();
    let table = &engine.bucket_alloc[&2];
    assert!(matches!(table.check(&BlockRef::new(2, 7, 0, 5)), Err(StorageError::StaleBlockRef { expected: 5, actual: 6 })));
    assert_eq!(table.get(7).unwrap().kind().unwrap(), BucketKind::Free);

    replay(&mut engine, alloc(BucketKind::Data, 7)).unwrap();
    engine.bucket_alloc.get_mut(&2).unwrap().add_live_sectors(7, 3, 256).unwrap();
    replay(&mut engine, alloc(BucketKind::Bad, 7)).unwrap();
    let bad = engine.bucket_alloc[&2].get(7).unwrap();
    assert_eq!((bad.kind().unwrap(), bad.generation, bad.live_sectors()), (BucketKind::Bad, 7, 3), "marked bad, sectors kept");

    let unknown = WalOp::BucketGenBump(BucketGenBump { disk_id: 2, bucket_no: 8, new_generation: 1 });
    assert!(matches!(replay(&mut engine, unknown), Err(EngineError::Storage(StorageError::UnknownBucket { bucket_no: 8 }))));
}

#[test]
fn in_a_two_disk_pool_each_disk_s_alloc_table_holds_only_its_own_buckets() {
    use mimisbrunnr_storage::{BucketAllocEntry, BucketKind};
    let tmp = TempDir::new().unwrap();
    let (cfg, devices) = pool_of(&tmp, 2);
    let mut de = DiskEngine::create(cfg).unwrap();
    assert!(!de.engine.bucket_alloc.contains_key(&1), "nothing allocated on disk 1: no table");
    assert!(de.pool.descriptors().get(1).unwrap().buckets_root.is_none());

    // The engine allocates nothing on disk 1 yet (ALLOCATION2): its buckets are put in its table.
    let second_disk: Vec<(u32, BucketAllocEntry)> = [1u32, 2, 3].map(|bucket| (bucket, BucketAllocEntry::new(7, BucketKind::Data, 0, 4))).to_vec();
    for (bucket, entry) in &second_disk {
        de.engine.bucket_alloc.entry(1).or_default().insert(*bucket, *entry);
    }
    de.checkpoint().unwrap();
    let disk_1_root = de.pool.descriptors().get(1).unwrap().buckets_root.clone().expect("disk 1's table is rooted in its descriptor");
    let disk_0_root = de.pool.descriptors().get(0).unwrap().buckets_root.clone().unwrap();
    assert_eq!(stored_descriptors(&de).get(1).unwrap().buckets_root.as_ref(), Some(&disk_1_root), "the committed descriptor roots it");
    // A checkpoint leaves an unchanged table where it was, and writes the primary's anew.
    de.checkpoint().unwrap();
    assert_eq!(de.pool.descriptors().get(1).unwrap().buckets_root.as_ref(), Some(&disk_1_root));
    assert_ne!(de.pool.descriptors().get(0).unwrap().buckets_root.as_ref(), Some(&disk_0_root));
    drop(de);

    let reopened = DiskEngine::open(&devices).unwrap();
    let disk_1: Vec<(u32, BucketAllocEntry)> = reopened.engine.bucket_alloc[&1].iter().map(|(bucket, entry)| (*bucket, *entry)).collect();
    assert_eq!(disk_1, second_disk);
    let disk_0 = primary_alloc(&reopened);
    assert!(disk_0.iter().all(|(_, entry)| entry.kind().unwrap() == BucketKind::Node), "only the trees' buckets on disk 0");
    assert!(second_disk.iter().all(|(bucket, _)| disk_0.get(*bucket).is_none()));
    assert_alloc_tables_hold_every_committed_region(&reopened, "two disks");
    // Used space is each disk's own live sectors.
    let status = reopened.pool_status();
    assert_eq!(status.disks[1].used_bytes, 3 * 4 * 4096);
    assert!(status.disks[0].used_bytes > 0);
    assert_eq!(status.disks[0].used_bytes, disk_0.live_bytes());
    assert_eq!(status.total_used, status.disks[0].used_bytes + status.disks[1].used_bytes);
}

#[test]
fn a_module_declaring_an_ad_hoc_name_keeps_the_local_tag_and_its_values_and_makes_the_bare_name_ambiguous() {
    // `collections` declares `year` too (ONTOLOGY-DESIGN "Names"): both tags stay, each under
    // its qualified name, and the bare name becomes an ambiguity error naming both.
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);
    let mut de = DiskEngine::create(cfg).unwrap();
    let red = de.engine.register_tag("red");
    let year = de.engine.register_tag("year");
    let oid = de.create_object(SYNC).unwrap();
    de.add_tag(oid, red, SYNC).unwrap();
    de.set_attr(oid, year, Value::Int(2026), SYNC).unwrap();
    let installed = de.install_ontology_module(parse(COLLECTIONS).unwrap(), SYNC).unwrap();
    assert_eq!(
        installed.names_made_ambiguous,
        [mimisbrunnr_ontology::AmbiguousName {
            name: "year".into(),
            candidates: vec!["local:year".into(), "collections:year".into()],
        }],
        "the install reports the name it took from the ad-hoc tag",
    );

    let check = |engine: &Engine| {
        let module_year = engine.resolve_tag_name("collections:year").expect("the module's own year");
        assert_ne!(module_year, year);
        assert_eq!(engine.resolve_tag_name("local:year"), Some(year), "the ad-hoc tag stays");
        assert_eq!(engine.resolve_tag_name("red"), Some(red), "an ad-hoc name no module claims stays bare");
        assert_eq!(engine.resolve_tag_name("year"), None);
        match engine.ontology.resolve("year") {
            Err(mimisbrunnr_ontology::OntologyError::AmbiguousName { candidates, .. }) => {
                assert_eq!(candidates.len(), 2, "{candidates:?}");
            }
            other => panic!("expected an ambiguous name, got {other:?}"),
        }
        assert_eq!(engine.terms.values_for(year, &Value::Int(2026)).len(), 1, "the object keeps its value");
        assert!(engine.terms.values_for(module_year, &Value::Int(2026)).is_empty(), "under the local key only");
        assert!(engine.terms.has(red, oid));
    };
    check(&de.engine);
    de.checkpoint().unwrap();
    drop(de);
    check(&DiskEngine::open(&cfg_path).unwrap().engine);
}

#[test]
fn all_twelve_migrated_structures_round_trip_together() {
    use mimisbrunnr_meta::{BackpointerKey, BackpointerValue, OwnerKind};
    use mimisbrunnr_storage::{BucketAllocEntry, BucketKind};

    // ChunkIndex + KvIndex + ForwardIndex + TagIndex + RangeIndex +
    // ObjectTable + Ontology + Subscriptions +
    // BackpointerTable + BucketAllocTable + FreespaceLru — commit,
    // drop, re-open; each must survive.
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);
    let mut de = DiskEngine::create(cfg).unwrap();
    // First, so the bare names `year` and `red` below name the module's and an ad-hoc tag;
    // installed after them, `collections:year` would make `year` ambiguous.
    de.install_ontology_module(parse(COLLECTIONS).unwrap(), SYNC).unwrap();

    // ChunkIndex.
    let blob_ref = mimisbrunnr_storage::BlobRef::new(0, 5050, 0, 4096);
    de.engine.chunk_index.insert_or_bump([0xc7u8; 32], blob_ref, 4096);

    // ObjectTable + ForwardIndex + TagIndex + KvIndex + RangeIndex via
    // the public surface.
    let red = de.engine.register_tag("red");
    let year = de.engine.register_tag("year");
    let oid = de.create_object(SYNC).unwrap();
    de.add_tag(oid, red, SYNC).unwrap();
    de.set_attr(oid, year, Value::Int(2026), SYNC).unwrap();

    // BackpointerTable.
    let bk = BackpointerKey::new(0, 7, 0, OwnerKind::Chunk, [9u8; 16]);
    let bv = BackpointerValue::new(1, 7).unwrap();
    de.engine.backpointer_table.insert(bk, bv);

    // BucketAllocTable.
    de.engine.bucket_alloc.get_mut(&0).unwrap().insert(9, BucketAllocEntry::new(13, BucketKind::Data, 0, 1));

    // Subscriptions.
    let _sub = de
        .subscribe(
            "watch-red".into(),
            Query::has_tag(red),
            ChangeInterest::ALL,
            Retention::default(),
        )
        .unwrap();

    // Sequences and placement rules.
    let playlist = de.engine.resolve_tag_name("playlist").unwrap();
    de.set_attr(oid, playlist, Value::Text("workout".into()), SYNC).unwrap();
    let list_term = de.engine.terms.id_of(playlist, &Value::Text("workout".into())).unwrap();
    de.append_to_collection(oid, list_term, SYNC).unwrap();
    de.add_placement_rule(mimisbrunnr_types::PlacementRule::Pin {
        query: Query::has_tag(red),
        tier: mimisbrunnr_types::StorageTier::Cold,
    })
    .unwrap();

    de.checkpoint().unwrap();
    let committed = de.committed_root().clone();
    drop(de);

    let de2 = DiskEngine::open(&cfg_path).unwrap();
    // Every tree is in the root list, which round-trips through the `Checkpoint` entry.
    assert_eq!(de2.committed_root(), &committed);
    use mimisbrunnr_storage::BtreeKind::*;
    let trees: Vec<_> = committed.entries().iter().map(|entry| entry.tree).collect();
    let mut every_tree =
        [ObjectRoots, Forward, TermDictionary, TermTable, Ontology, Subscriptions, Sequences, ChunkIndex, Backpointer, PoolState, DiskDescriptors, PlacementRules];
    every_tree.sort_by_key(|tree| *tree as u16);
    assert_eq!(trees, every_tree);
    assert_eq!(de2.engine.chunk_index.chunk_count(), 1);
    assert!(de2.engine.record(oid).is_some());
    let asserts = de2.engine.assertions(oid);
    assert!(asserts.iter().any(|(a, _)| matches!(a, Assertion::Tag(_))));
    let red2 = de2.engine.resolve_tag_name("red").unwrap();
    assert!(de2.engine.terms.has(red2, oid));
    let year2 = de2.engine.resolve_tag_name("year").unwrap();
    assert_eq!(de2.engine.terms.values_for(year2, &Value::Int(2026)).len(), 1);
    let bm = de2
        .engine
        .terms
        .within(year2, Bound::Included(&Value::Int(2025)), Bound::Excluded(&Value::Int(2027)));
    assert_eq!(bm.len(), 1);
    assert_eq!(de2.engine.backpointer_table.len(), 1);
    assert!(de2.engine.backpointer_table.get(&bk).is_some());
    // Bucket alloc.
    let ba = primary_alloc(&de2).get(9).unwrap();
    assert_eq!(ba.generation, 13);
    assert_eq!(de2.engine.subscriptions.subscriptions.len(), 1);
}

// ----- the root list names each tree at its region -----

#[test]
fn tags_paths_and_content_survive_reopen_and_every_bucket_written_is_in_the_alloc_table() {
    const PATHS: &str = "[module]\nid = \"paths\"\nversion = \"1.0.0\"\nname = \"Paths\"\n\n[[tags]]\nname = \"unix-path\"\nkind = \"attribute\"\nvalue_type = \"text\"\nhierarchy = \"/\"\n";
    let (setup, device) = small_memory_pool();
    let mut de = create_on_memory(setup, &device);
    de.install_ontology_module(parse(PATHS).unwrap(), SYNC).unwrap();
    let path_key = de.engine.resolve_tag_name("unix-path").unwrap();
    let tag = de.engine.register_tag("red");
    let path = |index: usize| Value::Text(format!("/usr/lib{}/file{index}", index % 3));
    let content = |index: usize| vec![index as u8; index * 50];
    let objects: Vec<ObjectId> = (0..20)
        .map(|index| {
            let oid = de.create_object(SYNC).unwrap();
            de.add_tag(oid, tag, SYNC).unwrap();
            de.set_attr(oid, path_key, path(index), SYNC).unwrap();
            de.write_blob(oid, &content(index), SYNC).unwrap();
            oid
        })
        .collect();
    de.close().unwrap();

    let de = open_on_memory(&device);
    for (index, &oid) in objects.iter().enumerate() {
        assert!(de.engine.terms.has(tag, oid));
        assert!(de.engine.terms.values_for(path_key, &path(index)).contains(oid.to_u64()));
        assert_eq!(de.read_blob(oid).unwrap().unwrap(), content(index));
    }
    // Nothing on the disk but the superblock copies, the journal and allocated buckets.
    let bucket_count = (device.capacity() >> 20) as u32;
    let mut bucket = vec![0u8; 1 << 20];
    for bucket_no in (1..bucket_count - 1).filter(|bucket_no| !de.superblock.journal_buckets().contains(bucket_no)) {
        device.read_at(u64::from(bucket_no) << 20, &mut bucket).unwrap();
        let allocated = primary_alloc(&de).get(bucket_no).is_some();
        assert!(allocated || bucket.iter().all(|&byte| byte == 0), "bucket {bucket_no} is written but in no table");
    }
}

#[test]
fn a_checkpoint_names_each_written_tree_at_a_live_node_bucket_after_the_journal() {
    use mimisbrunnr_storage::{BtreeKind, BucketKind};
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);
    let mut de = DiskEngine::create(cfg).unwrap();
    assert!(de.committed_root().get(BtreeKind::ObjectRoots).is_none(), "no object yet: no object roots");
    assert!(de.committed_root().get(BtreeKind::DiskDescriptors).is_some(), "create stores the descriptors");

    let tag = de.engine.register_tag("red");
    let oid = de.create_object(SYNC).unwrap();
    de.add_tag(oid, tag, SYNC).unwrap();
    de.checkpoint().unwrap();
    let root = de.committed_root().clone();
    // Superblocks and four journal buckets precede the first region.
    assert_eq!(primary_alloc(&de).iter().map(|(bucket, _)| *bucket).min(), Some(5));
    for (name, slot) in [
        ("term_dictionary", root.first_copy(BtreeKind::TermDictionary)),
        ("term_table", root.first_copy(BtreeKind::TermTable)),
        ("forward_index", root.first_copy(BtreeKind::Forward)),
        ("object_roots", root.first_copy(BtreeKind::ObjectRoots)),
        ("object_table", de.engine.object_table.regions().unwrap().nodes[1].0.copies()[0]),
        ("ontology", root.first_copy(BtreeKind::Ontology)),
    ] {
        assert!(!slot.is_null(), "{name} has a region");
        let entry = primary_alloc(&de).get(slot.bucket_no).expect("its bucket is in the table");
        assert_eq!(entry.kind().unwrap(), BucketKind::Node, "{name}");
        assert_eq!(entry.generation, slot.generation, "{name}");
        assert!(entry.live_sectors() >= 64, "{name}'s region counts as live");
    }
    drop(de);
    let reopened = DiskEngine::open(&cfg_path).unwrap();
    assert!(reopened.engine.terms.has(tag, oid));
}

#[test]
fn an_appended_tree_keeps_its_region_and_a_rewritten_one_moves_freeing_the_old_after_commit() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);
    let mut de = DiskEngine::create(cfg).unwrap();
    let tag = de.engine.register_tag("red");
    let first = de.create_object(SYNC).unwrap();
    de.add_tag(first, tag, SYNC).unwrap();
    de.checkpoint().unwrap();
    use mimisbrunnr_storage::BtreeKind::{ObjectRoots, TermTable};
    let before = de.committed_root().clone();
    let record_leaf = |de: &DiskEngine| de.engine.object_table.regions().unwrap().nodes[1].clone();
    let leaf_before = record_leaf(&de);
    let left_bucket = before.first_copy(ObjectRoots).bucket_no;
    let live_before = primary_alloc(&de).get(left_bucket).unwrap().live_sectors();

    // A new object raises the id high-water, which rewrites the object roots whole; its
    // record and its tag append a run to the record leaf and to the term table.
    let second = de.create_object(SYNC).unwrap();
    de.add_tag(second, tag, SYNC).unwrap();
    de.checkpoint().unwrap();
    let after = de.committed_root().clone();
    assert_eq!(after.first_copy(TermTable), before.first_copy(TermTable), "an append keeps the region");
    assert_eq!(record_leaf(&de), leaf_before, "a page run keeps the region");
    assert_ne!(after.first_copy(ObjectRoots), before.first_copy(ObjectRoots), "a rewrite moves");
    let left = primary_alloc(&de).get(left_bucket).unwrap();
    let freed = left.kind().unwrap() == mimisbrunnr_storage::BucketKind::Free;
    assert!(
        freed || left.live_sectors() < live_before + 64,
        "the region the object roots left stops counting as live",
    );
    drop(de);
    let reopened = DiskEngine::open(&cfg_path).unwrap();
    assert!(reopened.engine.record(first).is_some());
    assert!(reopened.engine.record(second).is_some());
    assert!(reopened.engine.terms.has(tag, second));
}

#[test]
fn trees_written_without_a_committed_root_reopen_on_the_previous_root_intact() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);
    let mut de = DiskEngine::create(cfg).unwrap();
    let tag = de.engine.register_tag("red");
    let first = de.create_object(SYNC).unwrap();
    de.add_tag(first, tag, SYNC).unwrap();
    de.checkpoint().unwrap();
    let committed = de.committed_root().clone();

    let second = de.create_object(SYNC).unwrap();
    de.add_tag(second, tag, SYNC).unwrap();
    // The crash: every tree is written, the object roots to a fresh region, and no root commits.
    de.save_index_state().unwrap();
    drop(de);

    let reopened = DiskEngine::open(&cfg_path).unwrap();
    assert_eq!(reopened.committed_root(), &committed);
    assert!(reopened.engine.record(first).is_some());
    assert!(reopened.engine.record(second).is_some(), "replayed from the journal");
    assert!(reopened.engine.terms.has(tag, first));
    assert!(reopened.engine.terms.has(tag, second));
}

// ----- the object table is a radix of positional page regions per origin node -----

#[test]
fn a_record_lies_on_disk_in_the_slot_of_its_local_id() {
    use mimisbrunnr_meta::{OBJECT_RECORD_SIZE, ObjectRecord, RadixNodeHeader};
    use mimisbrunnr_storage::{BtreeKind, page_region::PageRegion};

    let tmp = TempDir::new().unwrap();
    let (cfg, _) = small_pool(&tmp);
    let mut de = DiskEngine::create(cfg).unwrap();
    let oid = de.create_object(SYNC).unwrap();
    de.checkpoint().unwrap();
    let written = de.engine.record(oid).unwrap();

    let regions = de.engine.object_table.regions().unwrap();
    assert_eq!(Some(&regions.root), de.committed_root().get(BtreeKind::ObjectRoots));
    let (leaf, _) = &regions.nodes[1];
    let offset = leaf.copies()[0].byte_offset(de.superblock.bucket_size_log2);
    drop(de);

    let dev = mimisbrunnr_storage::FileBlockDevice::open_read_only(
        small_pool_disk_path(&tmp),
    )
    .unwrap();
    let region = PageRegion::open(&dev, offset, BtreeKind::ObjectTable).unwrap();
    let header = RadixNodeHeader { first_local: 0, node_id: oid.node_id(), _reserved: [0; 6] };
    assert_eq!(region.kind_header(), bytemuck::bytes_of(&header));
    let page = region.read_page(&dev, 0).unwrap();
    let at = oid.local_seq() as usize * OBJECT_RECORD_SIZE;
    let slot = &bytemuck::cast_slice::<u64, u8>(&page[..])[at..at + OBJECT_RECORD_SIZE];
    assert_eq!(ObjectRecord::decode(slot).unwrap(), written);
}

#[test]
fn objects_past_one_leaf_survive_a_crash_and_ids_of_cleared_leaves_are_never_reused() {
    use mimisbrunnr_meta::{LEAF_RECORDS, ObjectRecord};
    let (setup, device) = small_memory_pool();
    let mut de = create_on_memory(setup, &device);
    let mut objects: Vec<ObjectId> = (0..2_000).map(|_| de.create_object(SYNC).unwrap()).collect();
    de.checkpoint().unwrap();
    objects.extend((0..2_000).map(|_| de.create_object(SYNC).unwrap()));
    let records: Vec<_> = objects.iter().map(|oid| de.engine.record(*oid)).collect();
    drop(de); // the crash: the last objects are in the journal alone

    let mut de = open_on_memory(&device);
    assert_eq!(objects.iter().map(|oid| de.engine.record(*oid)).collect::<Vec<_>>(), records);
    let unreached = unreached_live_bytes(&de);
    de.checkpoint().unwrap();
    let nodes = de.engine.object_table.regions().unwrap().nodes.len();
    assert_eq!(nodes, 5, "object roots, one inner node and three leaves");

    // The second leaf's objects long deleted.
    for oid in objects.iter().filter(|oid| oid.local_seq() / LEAF_RECORDS == 1) {
        de.engine.object_table.insert(oid.to_u64(), ObjectRecord::cleared());
    }
    let next_local = de.engine.object_table.next_local(1);
    de.create_object(SYNC).unwrap();
    de.checkpoint().unwrap();
    assert_eq!(de.engine.object_table.regions().unwrap().nodes.len(), nodes - 1);
    assert_eq!(unreached_live_bytes(&de), unreached, "the dropped leaf and every moved node are freed");
    drop(de);

    let mut de = open_on_memory(&device);
    let cleared = ObjectId::from_parts(1, LEAF_RECORDS + 7);
    assert_eq!(de.engine.record(cleared), Some(ObjectRecord::cleared()));
    let tag = de.engine.register_tag("late");
    assert!(de.add_tag(cleared, tag, SYNC).is_err(), "a cleared id names no object");
    assert_eq!(de.create_object(SYNC).unwrap().local_seq(), next_local + 1);
}

fn small_pool_disk_path(tmp: &TempDir) -> std::path::PathBuf {
    tmp.path().join("disk0.img")
}

#[test]
fn term_regions_carry_their_tree_kinds_and_the_root_carries_the_counter() {
    use mimisbrunnr_index::FIRST_ALLOCATED_TERM_ID;
    use mimisbrunnr_storage::{BtreeKind, region::Region};

    let tmp = TempDir::new().unwrap();
    let (cfg, _) = small_pool(&tmp);
    let mut de = DiskEngine::create(cfg).unwrap();
    let key = de.engine.register_tag("year");
    let oid = de.create_object(SYNC).unwrap();
    de.set_attr(oid, key, Value::Int(2025), SYNC).unwrap();
    de.checkpoint().unwrap();
    let root = de.committed_root().clone();
    let bucket_size_log2 = de.superblock.bucket_size_log2;
    drop(de);

    assert_eq!(root.id_counter(mimisbrunnr_storage::IdKind::Term), FIRST_ALLOCATED_TERM_ID + 1);
    let dev = mimisbrunnr_storage::FileBlockDevice::open_read_only(small_pool_disk_path(&tmp)).unwrap();
    let dictionary = root.first_copy(BtreeKind::TermDictionary);
    Region::open(&dev, dictionary.byte_offset(bucket_size_log2), BtreeKind::TermDictionary).unwrap();
    let table = root.first_copy(BtreeKind::TermTable);
    Region::open(&dev, table.byte_offset(bucket_size_log2), BtreeKind::TermTable).unwrap();
}

/// The checkpoint hint the superblock on disk holds, read through a device of its own.
fn superblock_hint_on_disk(tmp: &TempDir) -> mimisbrunnr_storage::CheckpointHint {
    let device = mimisbrunnr_storage::FileBlockDevice::open(&small_pool_disk_path(tmp), 0).unwrap();
    mimisbrunnr_storage::Superblock::open(&device).unwrap().checkpoint_hint
}

#[test]
fn a_hundred_checkpoints_write_no_superblock_and_a_crash_after_one_mounts_at_it() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);
    let mut de = DiskEngine::create(cfg).unwrap();
    let at_create = superblock_hint_on_disk(&tmp);
    for _ in 0..100 {
        de.create_object(SYNC).unwrap();
        de.checkpoint().unwrap();
    }
    assert_eq!(superblock_hint_on_disk(&tmp), at_create, "no checkpoint wrote the superblock");
    let last = de.committed_root().clone();
    de.create_object(SYNC).unwrap();
    drop(de); // the crash: no clean unmount

    let reopened = DiskEngine::open(&cfg_path).unwrap();
    assert_eq!(reopened.jsets_read_at_mount(), None, "no hint: the journal is recovered whole");
    assert_eq!(reopened.committed_root(), &last, "mounts at the newest checkpoint");
    assert_eq!(reopened.engine.object_total(), 101, "and replays what followed it");
}

#[test]
fn a_clean_unmount_writes_the_hint_and_a_clean_mount_reads_one_jset() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);
    let mut de = DiskEngine::create(cfg).unwrap();
    let tag = de.engine.register_tag("red");
    let oid = de.create_object(SYNC).unwrap();
    de.add_tag(oid, tag, SYNC).unwrap();
    de.close().unwrap();

    let hint = superblock_hint_on_disk(&tmp);
    let reopened = DiskEngine::open(&cfg_path).unwrap();
    assert_eq!(reopened.jsets_read_at_mount(), Some(1), "the hinted jset alone");
    assert_eq!(reopened.committed_root().lsn, hint.lsn, "the hint is the newest checkpoint");
    assert!(reopened.engine.terms.has(tag, oid));

    // A crash after more checkpoints mounts at the newest, walking on from the stale hint.
    let mut reopened = reopened;
    let later = reopened.create_object(SYNC).unwrap();
    reopened.checkpoint().unwrap();
    let newest = reopened.committed_root().clone();
    drop(reopened);
    let again = DiskEngine::open(&cfg_path).unwrap();
    assert_eq!(again.jsets_read_at_mount(), Some(3), "the hinted jset, the object's and the checkpoint's");
    assert_eq!(again.committed_root(), &newest);
    assert!(again.engine.record(later).is_some());
}

#[test]
fn an_upgrade_dropping_a_carried_tag_is_blocked_and_one_dropping_an_unused_tag_applies() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);
    let mut de = DiskEngine::create(cfg).unwrap();
    de.install_ontology_module(parse(COLLECTIONS).unwrap(), SYNC).unwrap();
    let (top, queue) = (de.engine.resolve_tag_name("top").unwrap(), de.engine.resolve_tag_name("queue").unwrap());
    let oid = de.create_object(SYNC).unwrap();
    de.add_tag(oid, top, SYNC).unwrap();
    let version_two = COLLECTIONS.replace("version = \"1.0.0\"", "version = \"2.0.0\"");
    let without = |name: &str, collection: &str| {
        version_two.replace(&format!("[[tags]]\nname = \"{name}\"\nkind = \"label\"\ncollection = \"{collection}\"\n\n"), "")
    };
    let err = de.upgrade_ontology_module(parse(&without("top", "ranked")).unwrap(), SYNC).unwrap_err();
    assert!(
        matches!(&err, EngineError::UpgradeBlocked(report)
            if report.len() == 1
                && report[0].change == mimisbrunnr_ontology::BlockedChange::RemovesCarriedTag { tag: "collections:top".into() }
                && report[0].objects == 1),
        "{err:?}"
    );
    assert!(de.engine.ontology.tags.contains_key(&top));
    de.upgrade_ontology_module(parse(&without("queue", "ordered")).unwrap(), SYNC).unwrap();
    assert!(!de.engine.ontology.tags.contains_key(&queue), "no object carried it");
    drop(de);
    let de = DiskEngine::open(&cfg_path).unwrap();
    assert_eq!(de.engine.ontology.installed_modules["collections"].version, "2.0.0");
    assert!(!de.engine.ontology.tags.contains_key(&queue) && de.engine.terms.has(top, oid), "journaled");
}

#[test]
fn a_reopened_pool_reads_its_disk_through_the_bounded_block_cache() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);
    let mut de = DiskEngine::create(cfg).unwrap();
    let color = de.engine.register_tag("color");
    let oid = de.create_object(SYNC).unwrap();
    de.add_tag(oid, color, SYNC).unwrap();
    de.checkpoint().unwrap();
    drop(de);

    let de = DiskEngine::open(&cfg_path).unwrap();
    let stats = de.primary_device.stats();
    assert!(stats.misses > 0, "the mount read the disk through the cache");
    assert!(stats.resident_blocks <= de.primary_device.budget_blocks());
    assert!(de.engine.query_full(&Query::has_tag(color)).unwrap().contains(&oid));
}

#[test]
fn postings_stay_on_disk_after_mount_and_a_bounded_cache_answers_as_an_unbounded_one() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);
    let mut de = DiskEngine::create(cfg).unwrap();
    let tags: Vec<TagId> = (0..20).map(|index| de.engine.register_tag(&format!("t{index}"))).collect();
    let year = de.engine.register_tag("year");
    let mut objects = Vec::new();
    for index in 0..800u64 {
        let oid = de.create_object(Durability::Buffered { max_delay: std::time::Duration::from_secs(60) }).unwrap();
        for (position, tag) in tags.iter().enumerate() {
            if index % (position as u64 + 2) == 0 {
                de.engine.add_tag(oid, *tag).unwrap();
            }
        }
        de.engine.set_attr(oid, year, Value::Int(2000 + (index % 30) as i64)).unwrap();
        objects.push(oid);
    }
    de.checkpoint().unwrap();
    drop(de);

    let query = Query::And(vec![
        Query::has_tag(tags[0]),
        Query::Or(vec![Query::has_tag(tags[3]), Query::HasAttr { key: year, op: mimisbrunnr_types::CmpOp::Ge, value: Value::Int(2025) }]),
        Query::Not(Box::new(Query::has_tag(tags[5]))),
    ]);
    let unbounded = DiskEngine::open(&cfg_path).unwrap();
    assert_eq!(unbounded.engine.terms.held_entries(), 0, "no dictionary entry, term record or posting list is read at mount");
    let expected = unbounded.engine.query_full(&query).unwrap();
    assert_eq!(unbounded.engine.terms.held_entries(), 0, "nor kept after a query reads them");
    assert_eq!(unbounded.engine.forward_index.count(), 800, "the forward index reads through its tree");
    assert!(!expected.is_empty());
    drop(unbounded);

    let bounded = DiskEngine::open(&cfg_path).unwrap();
    bounded.primary_device.set_budget_blocks(4);
    bounded.primary_device.clear();
    assert_eq!(bounded.engine.query_full(&query).unwrap(), expected);
    let stats = bounded.primary_device.stats();
    assert!(stats.resident_blocks <= 4 && stats.evictions > 0, "{stats:?}");
}

// ----------------------------------------------------------------------
// Rules over attribute values (INDEX-DESIGN§2.4)
// ----------------------------------------------------------------------

const MEDIA_V1: &str = r#"
[module]
id = "media"
version = "1.0.0"
name = "Media"

[[tags]]
name = "flac"

[[tags]]
name = "audio"

[[tags]]
name = "source-file"

[[tags]]
name = "language"
kind = "attribute"

[[tags]]
name = "origin"
kind = "attribute"

[[tags]]
name = "mime"
kind = "attribute"

[[tags]]
name = "released"
kind = "attribute"
value_type = "timestamp"

[[tags]]
name = "released-month"
kind = "attribute"
"#;

const MEDIA_RULES: &str = r#"
[[rules]]
kind = "implies"
from = "flac"
to = "audio"

[[rules]]
kind = "value-implies"
key = "language"
value = "rust"
to = { key = "origin", value = "source" }

[[rules]]
kind = "value-implies"
key = "origin"
value = "source"
to = "source-file"

[[rules]]
kind = "value-implies"
key = "mime"
value = "audio/flac"
to = "flac"

[[rules]]
kind = "bucket"
key = "released"
out_key = "released-month"
granularity = "month"
"#;

fn media_v2() -> String {
    format!("{}{MEDIA_RULES}", MEDIA_V1.replace("version = \"1.0.0\"", "version = \"2.0.0\""))
}

/// An engine with the media module and its rules, and the ids of `names`.
fn media_engine<const N: usize>(names: [&str; N]) -> (Engine, [TagId; N]) {
    let mut engine = Engine::new(1);
    engine.install_ontology_module(parse(&media_v2()).unwrap()).unwrap();
    let ids = names.map(|name| engine.resolve_tag_name(name).unwrap());
    (engine, ids)
}

#[test]
fn a_new_implication_is_posted_for_objects_already_tagged_in_its_install_and_after_reopen() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);
    let mut de = DiskEngine::create(cfg).unwrap();
    let builds = de.engine.closure_builds;
    de.install_ontology_module(parse(MEDIA_V1).unwrap(), SYNC).unwrap();
    assert_eq!(de.engine.closure_builds, builds, "no rules changed: the closure tables stand");
    let (flac, audio) = (de.engine.resolve_tag_name("flac").unwrap(), de.engine.resolve_tag_name("audio").unwrap());
    let objects: Vec<ObjectId> = (0..3).map(|_| de.create_object(SYNC).unwrap()).collect();
    for oid in &objects {
        de.add_tag(*oid, flac, SYNC).unwrap();
    }
    de.checkpoint().unwrap();
    assert_eq!(de.engine.closure_builds, builds);
    de.upgrade_ontology_module(parse(&media_v2()).unwrap(), SYNC).unwrap();
    assert_eq!(de.engine.closure_builds, builds + 1, "the rules changed once");
    let audio_members = |engine: &Engine| engine.query(&Query::has_tag(audio)).unwrap().len();
    assert_eq!(audio_members(&de.engine), 3);
    drop(de);

    // The upgrade is journaled only: replay reworks the postings as the install did.
    let mut de = DiskEngine::open(&cfg_path).unwrap();
    assert_eq!(audio_members(&de.engine), 3);
    for oid in &objects {
        assert_eq!(de.engine.forward_index.tags_of(*oid), [flac], "forward entries keep direct terms only");
    }
    de.checkpoint().unwrap();
    drop(de);
    let de = DiskEngine::open(&cfg_path).unwrap();
    assert_eq!(audio_members(&de.engine), 3);
}

#[test]
fn a_derived_value_matches_without_a_forward_entry_change_and_value_rules_read_only_direct_values() {
    let (mut engine, [language, origin, source_file]) = media_engine(["language", "origin", "source-file"]);
    let (rust, source) = (Value::Text("rust".into()), Value::Text("source".into()));
    let rust_file = engine.create_object().unwrap();
    engine.set_attr(rust_file, language, rust.clone()).unwrap();
    let declared = engine.create_object().unwrap();
    engine.set_attr(declared, origin, source.clone()).unwrap();

    let sources = engine.terms.values_for(origin, &source);
    assert_eq!(sources.iter().collect::<Vec<_>>(), [rust_file.to_u64(), declared.to_u64()]);
    let rust_term = engine.terms.id_of(language, &rust).unwrap();
    assert_eq!(engine.forward_index.entry_of(rust_file).unwrap().terms.iter().copied().collect::<Vec<_>>(), [rust_term]);
    assert!(engine.assertions(rust_file).contains(&(Assertion::Attr { key: origin, value: source.clone() }, TagOrigin::Materialized)));
    // A derived value is terminal: `origin = source → source-file` reads direct values only.
    assert!(!engine.terms.has(source_file, rust_file));
    assert!(engine.terms.has(source_file, declared));

    // Asserting a derived value directly and taking it back leaves it derived.
    engine.set_attr(rust_file, origin, source.clone()).unwrap();
    assert!(engine.terms.has(source_file, rust_file));
    let origin_term = engine.terms.id_of(origin, &source).unwrap();
    engine.remove_attr(rust_file, origin_term).unwrap();
    assert!(engine.terms.values_for(origin, &source).contains(rust_file.to_u64()));
    assert!(!engine.terms.has(source_file, rust_file));
    // Taking the input away withdraws the derived value.
    engine.remove_attr(rust_file, rust_term).unwrap();
    assert!(!engine.terms.values_for(origin, &source).contains(rust_file.to_u64()));
}

#[test]
fn a_value_implied_tag_brings_its_implications_and_leaves_with_the_value() {
    let (mut engine, [mime, flac, audio]) = media_engine(["mime", "flac", "audio"]);
    let oid = engine.create_object().unwrap();
    assert!(!engine.terms.has(audio, oid));
    let flac_mime = Value::Text("audio/flac".into());
    engine.set_attr(oid, mime, flac_mime.clone()).unwrap();
    assert!(engine.terms.has(flac, oid) && engine.terms.has(audio, oid));
    assert!(engine.forward_index.tags_of(oid).is_empty());
    engine.remove_attr(oid, engine.terms.id_of(mime, &flac_mime).unwrap()).unwrap();
    assert!(!engine.terms.has(flac, oid) && !engine.terms.has(audio, oid));
}

#[test]
fn a_monthly_bucket_finds_the_month_and_moves_with_the_timestamp() {
    let (mut engine, [released, released_month]) = media_engine(["released", "released-month"]);
    const NANOS_PER_DAY: i64 = 86_400_000_000_000;
    // 2026-11-03 and 2026-12-01.
    let (november, december) = (Value::Timestamp(20_760 * NANOS_PER_DAY), Value::Timestamp(20_788 * NANOS_PER_DAY));
    let oid = engine.create_object().unwrap();
    engine.set_attr(oid, released, november.clone()).unwrap();
    let month = |engine: &Engine, label: &str| engine.terms.values_for(released_month, &Value::Text(label.into()));
    assert!(month(&engine, "2026-11").contains(oid.to_u64()));
    engine.remove_attr(oid, engine.terms.id_of(released, &november).unwrap()).unwrap();
    engine.set_attr(oid, released, december).unwrap();
    assert!(!month(&engine, "2026-11").contains(oid.to_u64()));
    assert!(month(&engine, "2026-12").contains(oid.to_u64()));
}

const FORMATS: &str = r#"
[module]
id = "formats"
version = "1.0.0"
name = "Formats"

[[tags]]
name = "flac"

[[tags]]
name = "mp3"

[[tags]]
name = "audio"

[[tags]]
name = "media"

[[tags]]
name = "lossless"

[[tags]]
name = "mime"
kind = "attribute"
"#;

/// Rules over `formats`; version 2 drops `flac → audio` and the `mime` rule.
fn listening(version: u8) -> String {
    let dropped = r#"
[[rules]]
kind = "implies"
from = "formats:flac"
to = "formats:audio"

[[rules]]
kind = "value-implies"
key = "formats:mime"
value = "audio/flac"
to = "formats:lossless"
"#;
    format!(
        "[module]\nid = \"listening\"\nversion = \"{version}.0.0\"\nname = \"Listening\"\n\n[requires]\n\"formats\" = \">=1.0\"\n\n\
         [[rules]]\nkind = \"implies\"\nfrom = \"formats:mp3\"\nto = \"formats:audio\"\n\n\
         [[rules]]\nkind = \"implies\"\nfrom = \"formats:audio\"\nto = \"formats:media\"\n{}",
        if version == 1 { dropped } else { "" }
    )
}

/// Objects over `formats` and `listening` version 1: flac and mp3, flac only, flac and
/// audio directly, the flac mime, the flac mime and lossless directly.
struct Listeners {
    both: ObjectId,
    flac_only: ObjectId,
    audio_direct: ObjectId,
    mime_only: ObjectId,
    lossless_direct: ObjectId,
}

fn tag_listeners(engine: &mut Engine) -> Listeners {
    let tag = |engine: &Engine, name: &str| engine.resolve_tag_name(&format!("formats:{name}")).unwrap();
    let (flac, mp3, audio, lossless, mime) =
        (tag(engine, "flac"), tag(engine, "mp3"), tag(engine, "audio"), tag(engine, "lossless"), tag(engine, "mime"));
    let mut object = |tags: &[TagId], with_mime: bool| {
        let oid = engine.create_object().unwrap();
        for tag in tags {
            engine.add_tag(oid, *tag).unwrap();
        }
        if with_mime {
            engine.set_attr(oid, mime, Value::Text("audio/flac".into())).unwrap();
        }
        oid
    };
    Listeners {
        both: object(&[flac, mp3], false),
        flac_only: object(&[flac], false),
        audio_direct: object(&[flac, audio], false),
        mime_only: object(&[], true),
        lossless_direct: object(&[lossless], true),
    }
}

/// `(audio, media, lossless)` membership of `oid`.
fn listening_terms(engine: &Engine, oid: ObjectId) -> (bool, bool, bool) {
    let has = |name: &str| engine.terms.has(engine.resolve_tag_name(&format!("formats:{name}")).unwrap(), oid);
    (has("audio"), has("media"), has("lossless"))
}

#[test]
fn an_upgrade_dropping_rules_withdraws_what_they_alone_derived_reading_suspects_only() {
    let mut engine = Engine::new(1);
    engine.install_ontology_module(parse(FORMATS).unwrap()).unwrap();
    engine.install_ontology_module(parse(&listening(1)).unwrap()).unwrap();
    let objects = tag_listeners(&mut engine);
    for oid in [objects.both, objects.flac_only, objects.audio_direct] {
        assert!(listening_terms(&engine, oid).0);
    }
    assert_eq!(listening_terms(&engine, objects.mime_only), (false, false, true));

    let reads = engine.rework_entry_reads;
    engine.upgrade_ontology_module(parse(&listening(2)).unwrap()).unwrap();
    assert_eq!(listening_terms(&engine, objects.both), (true, true, false), "mp3 still reaches audio");
    assert_eq!(listening_terms(&engine, objects.flac_only), (false, false, false), "audio and its ancestor go");
    assert_eq!(listening_terms(&engine, objects.audio_direct), (true, true, false), "audio is direct");
    assert_eq!(listening_terms(&engine, objects.mime_only), (false, false, false));
    assert_eq!(listening_terms(&engine, objects.lossless_direct), (false, false, true));
    // Suspects: the flac objects not kept by mp3 (2) and the objects with the mime (2).
    assert_eq!(engine.rework_entry_reads - reads, 4);
}

#[test]
fn removing_a_module_withdraws_what_its_rules_derived_before_and_after_reopen() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);
    let mut de = DiskEngine::create(cfg).unwrap();
    de.install_ontology_module(parse(FORMATS).unwrap(), SYNC).unwrap();
    de.install_ontology_module(parse(&listening(1)).unwrap(), SYNC).unwrap();
    let objects = tag_listeners(&mut de.engine);
    de.checkpoint().unwrap();
    de.remove_ontology_module("listening", mimisbrunnr_ontology::ScrubPolicy::Preserve, SYNC).unwrap();
    let expect = |engine: &Engine| {
        assert_eq!(listening_terms(engine, objects.both), (false, false, false));
        assert_eq!(listening_terms(engine, objects.flac_only), (false, false, false));
        assert_eq!(listening_terms(engine, objects.audio_direct), (true, false, false), "audio is direct, media was derived");
        assert_eq!(listening_terms(engine, objects.mime_only), (false, false, false));
        assert_eq!(listening_terms(engine, objects.lossless_direct), (false, false, true));
    };
    expect(&de.engine);
    drop(de);
    // The removal is journaled only: replay withdraws the postings as the removal did.
    let de = DiskEngine::open(&cfg_path).unwrap();
    assert!(!de.engine.ontology.installed_modules.contains_key("listening"));
    expect(&de.engine);
}

// ----------------------------------------------------------------------
// Constraints (ONTOLOGY-DESIGN "Rules and constraints")
// ----------------------------------------------------------------------

const BUILDS_V1: &str = r#"
[module]
id = "builds"
version = "1.0.0"
name = "Builds"

[[tags]]
name = "flac"

[[tags]]
name = "audio"

[[tags]]
name = "lossless"

[[tags]]
name = "profile"
kind = "attribute"

[[tags]]
name = "origin"
kind = "attribute"

[[rules]]
kind = "implies"
from = "flac"
to = "audio"
"#;

const BUILDS_CONSTRAINTS: &str = r#"
[[constraints]]
kind = "requires"
tag = "lossless"
needs = "audio"

[[constraints]]
kind = "requires"
tag = "profile"
needs = { key = "origin", value = "generated" }
"#;

fn builds_v2() -> String {
    format!("{}{BUILDS_CONSTRAINTS}", BUILDS_V1.replace("version = \"1.0.0\"", "version = \"2.0.0\""))
}

fn builds_engine<const N: usize>(names: [&str; N]) -> (Engine, [TagId; N]) {
    let mut engine = Engine::new(1);
    engine.install_ontology_module(parse(&builds_v2()).unwrap()).unwrap();
    let ids = names.map(|name| engine.resolve_tag_name(name).unwrap());
    (engine, ids)
}

#[test]
fn a_local_write_violating_requires_fails_and_changes_nothing() {
    let (mut engine, [flac, lossless, profile, origin]) = builds_engine(["flac", "lossless", "profile", "origin"]);
    let plain = engine.create_object().unwrap();
    let err = engine.add_tag(plain, lossless).unwrap_err();
    assert!(matches!(&err, EngineError::Requires { tag, needs, .. } if tag == "builds:lossless" && needs == "builds:audio"), "{err}");
    assert!(engine.forward_index.entry_of(plain).is_none_or(|entry| entry.tags.is_empty()));
    assert!(!engine.terms.has(lossless, plain));

    let audio = engine.create_object().unwrap();
    engine.add_tag(audio, flac).unwrap();
    engine.add_tag(audio, lossless).unwrap();
    assert!(matches!(engine.remove_tag(audio, flac), Err(EngineError::Requires { .. })), "losing what it needs violates too");
    assert!(engine.terms.has(flac, audio));

    let release = Value::Text("release".into());
    let source = engine.create_object().unwrap();
    engine.set_attr(source, origin, Value::Text("source".into())).unwrap();
    assert!(matches!(engine.set_attr(source, profile, release.clone()), Err(EngineError::Requires { .. })));
    assert!(engine.terms.id_of(profile, &release).is_none_or(|term| !engine.terms.members_of(term).is_some_and(|members| members.contains(source.to_u64()))));
    let generated = engine.create_object().unwrap();
    engine.set_attr(generated, origin, Value::Text("generated".into())).unwrap();
    engine.set_attr(generated, profile, release).unwrap();
    assert!(engine.constraint_violations().unwrap().is_empty());
}

#[test]
fn an_applied_batch_violating_requires_is_accepted_and_reported_until_a_later_batch_satisfies_it() {
    let (mut engine, [flac, lossless]) = builds_engine(["flac", "lossless"]);
    let oid = ObjectId::from_parts(2, 7);
    let mut lsn = 0;
    let mut apply = |engine: &mut Engine, op: OpKind| {
        lsn += 1;
        let (kind, payload) = project_op(&op, 0).encode().unwrap();
        replay_wal_op(engine, kind, &payload, lsn, 0).unwrap();
    };
    apply(&mut engine, OpKind::CreateObject { oid });
    apply(&mut engine, OpKind::AddTag { oid, tag: lossless });
    let violations = engine.constraint_violations().unwrap();
    assert_eq!(violations.len(), 1);
    assert_eq!(
        (engine.constraint_name(&violations[0].constraint).as_str(), violations[0].objects.as_slice()),
        ("requires tag=\"builds:lossless\" needs=\"builds:audio\"", [oid].as_slice())
    );
    apply(&mut engine, OpKind::AddTag { oid, tag: flac });
    assert!(engine.constraint_violations().unwrap().is_empty(), "the second batch makes it audio");
}

#[test]
fn installing_a_constraint_reports_existing_violators_without_changing_them() {
    let mut engine = Engine::new(1);
    engine.install_ontology_module(parse(BUILDS_V1).unwrap()).unwrap();
    let tag = |engine: &Engine, name: &str| engine.resolve_tag_name(name).unwrap();
    let (flac, lossless) = (tag(&engine, "flac"), tag(&engine, "lossless"));
    let violators: Vec<ObjectId> = (0..2).map(|_| engine.create_object().unwrap()).collect();
    for oid in &violators {
        engine.add_tag(*oid, lossless).unwrap();
    }
    let audio = engine.create_object().unwrap();
    engine.add_tag(audio, flac).unwrap();
    engine.add_tag(audio, lossless).unwrap();

    let result = engine.upgrade_ontology_module(parse(&builds_v2()).unwrap()).unwrap();
    assert_eq!(result.violations.len(), 1, "{:?}", result.violations);
    assert_eq!(result.violations[0].objects, violators);
    for oid in &violators {
        assert!(engine.terms.has(lossless, *oid), "reported, not changed");
    }
}

// ----------------------------------------------------------------------
// Scrub policies (ONTOLOGY-DESIGN "Removal and scrub policies")
// ----------------------------------------------------------------------

const MIXING: &str = "[module]\nid = \"mixing\"\nversion = \"1.0.0\"\nname = \"Mixing\"\n\n[[tags]]\nname = \"shared\"\n\n[[tags]]\nname = \"only-mixing\"\n\n[[tags]]\nname = \"bpm\"\nkind = \"attribute\"\nvalue_type = \"int\"\n";
const DECKS: &str = "[module]\nid = \"decks\"\nversion = \"1.0.0\"\nname = \"Decks\"\n\n[[tags]]\nname = \"mixing:shared\"\n";

/// Remove `mixing` under `policy` from a pool where one object carries all three of its
/// tags and `decks` shares one; returns, after a reopen replaying the removal, whether the
/// ontology still has `shared`, `only-mixing` and `bpm`, and whether the object still carries
/// each.
fn after_removal(policy: mimisbrunnr_ontology::ScrubPolicy) -> ([bool; 3], [bool; 3]) {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);
    let mut de = DiskEngine::create(cfg).unwrap();
    de.install_ontology_module(parse(MIXING).unwrap(), SYNC).unwrap();
    de.install_ontology_module(parse(DECKS).unwrap(), SYNC).unwrap();
    let ids = ["mixing:shared", "only-mixing", "bpm"].map(|name| de.engine.resolve_tag_name(name).unwrap());
    let oid = de.create_object(SYNC).unwrap();
    de.add_tag(oid, ids[0], SYNC).unwrap();
    de.add_tag(oid, ids[1], SYNC).unwrap();
    de.set_attr(oid, ids[2], Value::Int(128), SYNC).unwrap();
    de.checkpoint().unwrap();
    de.remove_ontology_module("mixing", policy, SYNC).unwrap();
    drop(de);
    let de = DiskEngine::open(&cfg_path).unwrap();
    let entry = de.engine.forward_index.entry_of(oid).unwrap_or_default();
    let carries = [entry.tags.contains(&ids[0]), entry.tags.contains(&ids[1]), !entry.terms.is_empty()];
    (ids.map(|tag| de.engine.ontology.tags.contains_key(&tag)), carries)
}

#[test]
fn preserve_keeps_the_tags_as_orphans_on_their_objects_after_reopen() {
    assert_eq!(after_removal(mimisbrunnr_ontology::ScrubPolicy::Preserve), ([true; 3], [true; 3]));
}

#[test]
fn remove_unique_drops_the_tags_no_other_module_declares_from_objects_and_ontology_after_reopen() {
    assert_eq!(
        after_removal(mimisbrunnr_ontology::ScrubPolicy::RemoveUnique),
        ([true, false, false], [true, false, false]),
        "the tag `decks` also declares survives"
    );
}

#[test]
fn purge_drops_every_tag_the_module_declares_after_reopen() {
    assert_eq!(after_removal(mimisbrunnr_ontology::ScrubPolicy::Purge), ([false; 3], [false; 3]));
}

// ----------------------------------------------------------------------
// Relation predicates (ONTOLOGY-DESIGN "Relation predicates")
// ----------------------------------------------------------------------

const SOFTWARE: &str = r#"
[module]
id = "software"
version = "1.0.0"
name = "Software"

[[tags]]
name = "derived-from"
kind = "predicate"
inverse = "produces"
transitive = true

[[tags]]
name = "part-of"
kind = "predicate"
composite = true

[[tags]]
name = "links"
kind = "predicate"

[[tags]]
name = "role"
kind = "attribute"

[[tags]]
name = "object-file"

[[constraints]]
kind = "relation-target"
predicate = "links"
needs = { key = "role", value = "library" }
"#;

#[test]
fn a_predicate_is_no_tag_and_a_relation_target_constraint_guards_its_edges() {
    let mut engine = Engine::new(1);
    engine.install_ontology_module(parse(SOFTWARE).unwrap()).unwrap();
    let tag = |engine: &Engine, name: &str| engine.resolve_tag_name(name).unwrap();
    let (derived_from, links, role, object_file) =
        (tag(&engine, "derived-from"), tag(&engine, "links"), tag(&engine, "role"), tag(&engine, "object-file"));
    let program = engine.create_object().unwrap();
    assert!(matches!(
        engine.add_tag(program, derived_from),
        Err(EngineError::Ontology(mimisbrunnr_ontology::OntologyError::PredicateAsTag(_)))
    ));
    let other = engine.create_object().unwrap();
    assert!(matches!(
        engine.add_relation(program, object_file, other),
        Err(EngineError::Ontology(mimisbrunnr_ontology::OntologyError::NotAPredicate(_)))
    ));

    let plain = engine.create_object().unwrap();
    let err = engine.add_relation(program, links, plain).unwrap_err();
    assert!(matches!(&err, EngineError::RelationTarget { needs, .. } if needs == "software:role = library"), "{err}");
    assert!(engine.forward_index.entry_of(program).is_none_or(|entry| entry.terms.is_empty()), "the subject is unchanged");
    let library = engine.create_object().unwrap();
    engine.set_attr(library, role, Value::Text("library".into())).unwrap();
    engine.add_relation(program, links, library).unwrap();
    assert!(engine.constraint_violations().unwrap().is_empty());
}

#[test]
fn deleting_a_whole_deletes_its_parts_each_journaled_and_replay_repeats_them() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);
    let mut de = DiskEngine::create(cfg).unwrap();
    de.install_ontology_module(parse(SOFTWARE).unwrap(), SYNC).unwrap();
    let (part_of, derived_from) =
        (de.engine.resolve_tag_name("part-of").unwrap(), de.engine.resolve_tag_name("derived-from").unwrap());
    let main_o = de.create_object(SYNC).unwrap();
    let text = de.create_object(SYNC).unwrap();
    let debug_info = de.create_object(SYNC).unwrap();
    let vesper = de.create_object(SYNC).unwrap();
    de.add_relation(text, part_of, main_o, SYNC).unwrap();
    de.add_relation(debug_info, part_of, main_o, SYNC).unwrap();
    de.add_relation(vesper, derived_from, main_o, SYNC).unwrap();
    de.checkpoint().unwrap();
    de.delete_object(main_o, SYNC).unwrap();
    let alive = |engine: &Engine, oid: ObjectId| {
        engine.record(oid).unwrap().state().unwrap() != mimisbrunnr_types::ObjectState::Tombstoned
    };
    let expect = |engine: &Engine| {
        assert!(!alive(engine, main_o) && !alive(engine, text) && !alive(engine, debug_info));
        assert!(alive(engine, vesper), "vesper only derives from main.o");
    };
    expect(&de.engine);
    drop(de);
    // The deletions are journaled only, one `DeleteObject` each: replay repeats all three.
    let de = DiskEngine::open(&cfg_path).unwrap();
    expect(&de.engine);
}

// ----------------------------------------------------------------------
// The step-driven engine (JOURNAL-DESIGN§1.4, §1.5)
// ----------------------------------------------------------------------

#[test]
fn step_alone_runs_node_flushes_in_the_background_band_and_checkpoints_when_due() {
    use mimisbrunnr_engine::{CheckpointReason, IndexNode, ReclaimBand, Work};
    let tmp = TempDir::new().unwrap();
    let (cfg, _) = small_pool(&tmp);
    let mut de = DiskEngine::create(cfg).unwrap();
    let year = de.engine.register_tag("year");
    let oid = de.create_object(SYNC).unwrap();
    de.checkpoint().unwrap();
    let now = |de: &DiskEngine| de.engine.clock.latest().physical_ns;
    assert!(de.step(now(&de), 8).unwrap().is_empty(), "nothing is due after a checkpoint");

    // Many values: the term dictionary carries the most pin pressure.
    let mut value = 0;
    while ReclaimBand::of(de.wal.fill_percent()) < ReclaimBand::Background {
        de.set_attr(oid, year, Value::Int(value), SYNC).unwrap();
        value += 1;
        assert!(value < 100_000, "the journal never filled");
    }
    let due = de.due(now(&de));
    assert_eq!((due.node_flushes.first(), due.checkpoint), (Some(&IndexNode::Terms), None), "{due:?}");
    let checkpoint_lsn = de.wal.last_checkpoint_lsn();
    assert_eq!(de.step(now(&de), 1).unwrap(), [Work::NodeFlush(IndexNode::Terms)]);
    assert!(!de.engine.node_pin(IndexNode::Terms).is_active(), "the flush cleared its pin");
    assert_eq!(de.wal.last_checkpoint_lsn(), checkpoint_lsn, "a node flush is no checkpoint");

    let later = now(&de) + mimisbrunnr_engine::CHECKPOINT_AFTER.as_nanos() as i64;
    let ran = de.step(later, usize::MAX).unwrap();
    assert_eq!(ran.last(), Some(&Work::Checkpoint(CheckpointReason::Elapsed)), "{ran:?}");
    assert!(de.wal.last_checkpoint_lsn() > checkpoint_lsn);
    assert!(de.step(later, usize::MAX).unwrap().is_empty());
}

#[test]
fn a_reopen_after_node_flushes_without_a_checkpoint_replays_to_the_same_state_and_keeps_term_ids_apart() {
    use mimisbrunnr_engine::IndexNode;
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);
    let mut de = DiskEngine::create(cfg).unwrap();
    let (year, flagged) = (de.engine.register_tag("year"), de.engine.register_tag("flagged"));
    let objects: Vec<ObjectId> = (0..4).map(|_| de.create_object(SYNC).unwrap()).collect();
    de.checkpoint().unwrap();
    for (index, oid) in objects.iter().enumerate() {
        de.set_attr(*oid, year, Value::Int(2000 + index as i64), SYNC).unwrap();
    }
    // The dictionary and forward index hold ids past the committed root's counter.
    de.flush_node(IndexNode::Terms).unwrap();
    de.flush_node(IndexNode::Forward).unwrap();
    de.add_tag(objects[0], flagged, SYNC).unwrap();
    de.set_attr(objects[1], year, Value::Int(1999), SYNC).unwrap();
    let state = |engine: &Engine| {
        let years: Vec<Vec<Value>> = objects.iter().map(|oid| text_values(engine, year, *oid)).collect();
        (years, engine.query_full(&Query::has_tag(flagged)).unwrap())
    };
    let live = state(&de.engine);
    let ids_before: Vec<u64> = (1999..2004).map(|year_value| de.engine.terms.id_of(year, &Value::Int(year_value)).unwrap()).collect();
    drop(de);

    let mut de = DiskEngine::open(&cfg_path).unwrap();
    assert_eq!(state(&de.engine), live, "replay over the flushed runs reproduces the state");
    let ids_after: Vec<u64> = (1999..2004).map(|year_value| de.engine.terms.id_of(year, &Value::Int(year_value)).unwrap()).collect();
    assert_eq!(ids_after, ids_before, "every value keeps its id");
    de.set_attr(objects[2], year, Value::Int(3000), SYNC).unwrap();
    let fresh = de.engine.terms.id_of(year, &Value::Int(3000)).unwrap();
    assert!(!ids_before.contains(&fresh), "a new value never takes a flushed id");
}

// ----------------------------------------------------------------------
// The query algebra (SPECIFICATION-DESIGN§2.3)
// ----------------------------------------------------------------------

#[test]
fn not_is_the_complement_within_the_live_objects_and_system_labels_stay_out_of_forward_entries() {
    let tmp = TempDir::new().unwrap();
    let (cfg, _) = small_pool(&tmp);
    let mut de = DiskEngine::create(cfg).unwrap();
    let flagged = de.engine.register_tag("flagged");
    let (tagged, plain, doomed) = (de.create_object(SYNC).unwrap(), de.create_object(SYNC).unwrap(), de.create_object(SYNC).unwrap());
    de.add_tag(tagged, flagged, SYNC).unwrap();
    de.delete_object(doomed, SYNC).unwrap();
    let not_flagged = Query::Not(Box::new(Query::has_tag(flagged)));
    assert_eq!(de.engine.query_full(&not_flagged).unwrap(), [plain], "untagged and live: never the tombstone");

    let object_label = de.engine.resolve_tag_name("_object").unwrap();
    for oid in [tagged, plain] {
        assert!(!de.engine.forward_index.tags_of(oid).contains(&object_label), "a system label lives in postings only");
    }
    assert_eq!(de.engine.query_full(&Query::has_tag(object_label)).unwrap(), [tagged, plain]);
    assert!(de.engine.query_full(&Query::HasTag { tag: object_label, direct: true }).unwrap().is_empty());
}

// ----------------------------------------------------------------------
// Forced upgrades and migration (ONTOLOGY-DESIGN "Upgrade")
// ----------------------------------------------------------------------

const CATALOG: &str = "[module]\nid = \"catalog\"\nversion = \"1.0.0\"\nname = \"Catalog\"\n\n[[tags]]\nname = \"bpm\"\nkind = \"attribute\"\nvalue_type = \"text\"\n\n[[tags]]\nname = \"title\"\nkind = \"attribute\"\nvalue_type = \"text\"\nngram = 3\n\n[[tags]]\nname = \"old\"\n\n[[tags]]\nname = \"new\"\n";

fn catalog_v2(from: &str, to: &str) -> mimisbrunnr_ontology::CompiledModule {
    mimisbrunnr_ontology_compiler::compile(&CATALOG.replace("version = \"1.0.0\"", "version = \"2.0.0\"").replace(from, to)).unwrap()
}

#[test]
fn a_value_type_change_is_blocked_with_counts_and_forced_converts_or_drops_values_through_reopen() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);
    let mut de = DiskEngine::create(cfg).unwrap();
    de.install_ontology_module(parse(CATALOG).unwrap(), SYNC).unwrap();
    let bpm = de.engine.resolve_tag_name("bpm").unwrap();
    let (numeric, wordy) = (de.create_object(SYNC).unwrap(), de.create_object(SYNC).unwrap());
    de.set_attr(numeric, bpm, Value::Text("120".into()), SYNC).unwrap();
    de.set_attr(wordy, bpm, Value::Text("fast".into()), SYNC).unwrap();
    de.checkpoint().unwrap();
    let to_int = || catalog_v2("name = \"bpm\"\nkind = \"attribute\"\nvalue_type = \"text\"", "name = \"bpm\"\nkind = \"attribute\"\nvalue_type = \"int\"");

    let err = de.upgrade_compiled_module(to_int(), false, SYNC).unwrap_err();
    let EngineError::UpgradeBlocked(report) = err else { panic!("{err:?}") };
    assert_eq!((report.len(), report[0].objects, report[0].converted, report[0].dropped), (1, 2, 1, 1), "{report:?}");
    assert!(report[0].plan.contains("migrate catalog:bpm --to"), "{}", report[0].plan);
    assert_eq!(de.engine.terms.values_for(bpm, &Value::Text("120".into())).len(), 1, "nothing changed");

    de.upgrade_compiled_module(to_int(), true, SYNC).unwrap();
    let held = |engine: &Engine, oid: ObjectId| text_values(engine, bpm, oid);
    assert_eq!((held(&de.engine, numeric), held(&de.engine, wordy)), (vec![Value::Int(120)], vec![]));
    drop(de);
    let de = DiskEngine::open(&cfg_path).unwrap();
    assert_eq!((held(&de.engine, numeric), held(&de.engine, wordy)), (vec![Value::Int(120)], vec![]), "after replay");
}

#[test]
fn a_forced_removal_drops_a_carried_label_and_migrate_lets_the_removal_apply_unforced() {
    let setup = || {
        let mut engine = Engine::new(1);
        engine.install_ontology_module(parse(CATALOG).unwrap()).unwrap();
        let (old, new) = (engine.resolve_tag_name("old").unwrap(), engine.resolve_tag_name("new").unwrap());
        let objects: Vec<ObjectId> = (0..2).map(|_| engine.create_object().unwrap()).collect();
        for oid in &objects {
            engine.add_tag(*oid, old).unwrap();
        }
        (engine, old, new, objects)
    };
    let without_old = || catalog_v2("[[tags]]\nname = \"old\"\n\n", "");

    let (mut forced, _, _, objects) = setup();
    forced.upgrade_compiled_module(without_old(), true).unwrap();
    assert!(objects.iter().all(|oid| forced.forward_index.tags_of(*oid).is_empty()), "the label left its objects");

    let (mut engine, old, new, objects) = setup();
    assert!(matches!(engine.upgrade_compiled_module(without_old(), false), Err(EngineError::UpgradeBlocked(_))));
    engine.migrate(old, new).unwrap();
    engine.upgrade_compiled_module(without_old(), false).unwrap();
    assert!(objects.iter().all(|oid| engine.forward_index.tags_of(*oid) == [new]));
    assert!(!engine.ontology.tags.contains_key(&old));
}

#[test]
fn a_forced_ngram_change_keeps_contains_finding_the_key_s_values() {
    let mut engine = Engine::new(1);
    engine.install_ontology_module(parse(CATALOG).unwrap()).unwrap();
    let title = engine.resolve_tag_name("title").unwrap();
    let oid = engine.create_object().unwrap();
    engine.set_attr(oid, title, Value::Text("moonlight sonata".into())).unwrap();
    let finds = |engine: &Engine, needle: &str| {
        engine.terms.contains_postings(title, needle).unwrap().iter().any(|postings| postings.contains(oid.to_u64()))
    };
    assert!(finds(&engine, "light"));
    engine.upgrade_compiled_module(catalog_v2("ngram = 3", "ngram = 4"), true).unwrap();
    assert_eq!(engine.ontology.tags[&title].key_options.ngram, 4);
    assert!(finds(&engine, "light") && finds(&engine, "sonat"));
}

// ----------------------------------------------------------------------
// Record fields and system labels (ONTOLOGY-DESIGN "Tags and attribute keys")
// ----------------------------------------------------------------------

const NANOS_PER_DAY: i64 = 86_400_000_000_000;

/// An engine with the core ontology and `module`.
fn core_engine(module: &str) -> Engine {
    let mut engine = Engine::new(1);
    engine.install_compiled_module(mimisbrunnr_ontology::core_module().unwrap(), "system").unwrap();
    engine.install_ontology_module(parse(module).unwrap()).unwrap();
    engine
}

/// Move `engine`'s clock `days` days past its last reading.
fn later(engine: &mut Engine, days: i64) {
    let mut ahead = engine.clock.latest();
    ahead.physical_ns += days * NANOS_PER_DAY;
    engine.clock.observe(ahead);
}

fn text_values(engine: &Engine, key: TagId, oid: ObjectId) -> Vec<Value> {
    engine
        .terms
        .values_of(key)
        .unwrap()
        .into_iter()
        .filter(|(value, _)| engine.terms.values_for(key, value).contains(oid.to_u64()))
        .map(|(value, _)| value)
        .collect()
}

#[test]
fn a_monthly_bucket_on_modified_finds_the_month_and_a_content_rewrite_next_month_moves_it() {
    let module = "[module]\nid = \"recent\"\nversion = \"1.0.0\"\nname = \"Recent\"\n\n[[tags]]\nname = \"modified-month\"\nkind = \"attribute\"\n\n[[rules]]\nkind = \"bucket\"\nkey = \"systems.metta.core:modified\"\nout_key = \"modified-month\"\ngranularity = \"month\"\n";
    // An object written before the rule installs is bucketed by the install.
    let mut engine = Engine::new(1);
    engine.install_compiled_module(mimisbrunnr_ontology::core_module().unwrap(), "system").unwrap();
    let early = engine.create_object().unwrap();
    engine.write_inline(early, b"first").unwrap();
    engine.install_ontology_module(parse(module).unwrap()).unwrap();
    let month_key = engine.resolve_tag_name("modified-month").unwrap();
    let month = |engine: &Engine, oid: ObjectId| {
        mimisbrunnr_ontology::bucket(&Value::Timestamp(engine.record(oid).unwrap().modified_ns), mimisbrunnr_ontology::GRANULARITY_MONTH).unwrap()
    };
    assert_eq!(text_values(&engine, month_key, early), [month(&engine, early)]);

    let oid = engine.create_object().unwrap();
    engine.write_inline(oid, b"v1").unwrap();
    let first_month = month(&engine, oid);
    assert_eq!(text_values(&engine, month_key, oid), std::slice::from_ref(&first_month));
    later(&mut engine, 40);
    engine.write_inline(oid, b"v2").unwrap();
    let next_month = month(&engine, oid);
    assert_ne!(next_month, first_month);
    assert_eq!(text_values(&engine, month_key, oid), [next_month], "the rewrite moved it");
}

#[test]
fn replayed_content_and_tag_writes_keep_their_times_and_record_field_buckets() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path) = small_pool(&tmp);
    let mut de = DiskEngine::create(cfg).unwrap();
    let module = "[module]\nid = \"recent\"\nversion = \"1.0.0\"\nname = \"Recent\"\n\n[[tags]]\nname = \"modified-day\"\nkind = \"attribute\"\n\n[[tags]]\nname = \"changed-day\"\nkind = \"attribute\"\n\n[[tags]]\nname = \"draft\"\n\n[[rules]]\nkind = \"bucket\"\nkey = \"systems.metta.core:modified\"\nout_key = \"modified-day\"\ngranularity = \"day\"\n\n[[rules]]\nkind = \"bucket\"\nkey = \"systems.metta.core:changed\"\nout_key = \"changed-day\"\ngranularity = \"day\"\n";
    de.install_ontology_module(parse(module).unwrap(), SYNC).unwrap();
    let small = de.create_object(SYNC).unwrap();
    let large = de.create_object(SYNC).unwrap();
    let unpinned = de.create_object(SYNC).unwrap();
    de.checkpoint().unwrap();
    // Written at the wall clock's own time: replay must restore that exact time.
    de.write_blob(unpinned, b"now", SYNC).unwrap();
    later(&mut de.engine, 3);
    de.write_blob(small, b"inline", SYNC).unwrap();
    de.write_blob(large, &[9; 100], SYNC).unwrap();
    later(&mut de.engine, 2);
    de.add_tag(small, de.engine.resolve_tag_name("draft").unwrap(), SYNC).unwrap();
    let snapshot = |engine: &Engine| {
        let key = |name: &str| engine.resolve_tag_name(name).unwrap();
        [small, large, unpinned].map(|oid| {
            let record = engine.record(oid).unwrap();
            (record.modified_ns, text_values(engine, key("modified-day"), oid), text_values(engine, key("changed-day"), oid))
        })
    };
    let live = snapshot(&de.engine);
    assert_ne!(live[0].2, live[0].1, "the retag moved `changed` past `modified`");
    drop(de);
    // Journaled only since the checkpoint: replay gives each change its entry's time.
    let de = DiskEngine::open(&cfg_path).unwrap();
    assert_eq!(snapshot(&de.engine), live);
}

#[test]
fn growing_content_past_a_size_class_adds_the_tag_its_value_implies_and_shrinking_removes_it() {
    let module = "[module]\nid = \"sizes\"\nversion = \"1.0.0\"\nname = \"Sizes\"\n\n[[tags]]\nname = \"size-class\"\nkind = \"attribute\"\nvalue_type = \"int\"\n\n[[tags]]\nname = \"large-file\"\n\n[[rules]]\nkind = \"bucket\"\nkey = \"systems.metta.core:size\"\nout_key = \"size-class\"\ngranularity = \"pow2-30\"\n\n[[rules]]\nkind = \"value-implies\"\nkey = \"size-class\"\nvalue = \"1073741824\"\nto = \"large-file\"\n";
    let mut engine = core_engine(module);
    let large_file = engine.resolve_tag_name("large-file").unwrap();
    let oid = engine.create_object().unwrap();
    let mut lsn = 0;
    let mut write = |engine: &mut Engine, size: u64| {
        lsn += 1;
        let (kind, payload) = project_op(&OpKind::WriteBlob { oid, content_hash: [7; 32], size, extent_sum: 0, replicas: Default::default() }, 0).encode().unwrap();
        replay_wal_op(engine, kind, &payload, lsn, 0).unwrap();
    };
    write(&mut engine, 1_500_000_000);
    assert!(engine.terms.has(large_file, oid));
    write(&mut engine, 10);
    assert!(!engine.terms.has(large_file, oid));
}

#[test]
fn a_daily_bucket_on_changed_follows_a_retag_without_rewriting_the_record() {
    let module = "[module]\nid = \"touched\"\nversion = \"1.0.0\"\nname = \"Touched\"\n\n[[tags]]\nname = \"changed-day\"\nkind = \"attribute\"\n\n[[tags]]\nname = \"draft\"\n\n[[tags]]\nname = \"final\"\n\n[[rules]]\nkind = \"bucket\"\nkey = \"systems.metta.core:changed\"\nout_key = \"changed-day\"\ngranularity = \"day\"\n";
    let mut engine = core_engine(module);
    let tag = |engine: &Engine, name: &str| engine.resolve_tag_name(name).unwrap();
    let (day_key, draft, finished) = (tag(&engine, "changed-day"), tag(&engine, "draft"), tag(&engine, "final"));
    let oid = engine.create_object().unwrap();
    engine.add_tag(oid, draft).unwrap();
    let record_before = engine.record(oid).unwrap();
    let first_day = text_values(&engine, day_key, oid);
    assert_eq!(first_day.len(), 1);
    later(&mut engine, 2);
    engine.add_tag(oid, finished).unwrap();
    let second_day = text_values(&engine, day_key, oid);
    assert_eq!(second_day.len(), 1);
    assert_ne!(second_day, first_day, "the retag moved it to that day's bucket");
    assert_eq!(engine.record(oid).unwrap().as_bytes(), record_before.as_bytes(), "the record is untouched");
}

/// The 4 KiB blocks a reopened pool of `path_count` paths reads to resolve one of them.
fn blocks_read_resolving_a_path(path_count: usize) -> u64 {
    const PATHS: &str = "[module]\nid = \"paths\"\nversion = \"1.0.0\"\nname = \"Paths\"\n\n[[tags]]\nname = \"unix-path\"\nkind = \"attribute\"\nvalue_type = \"text\"\nhierarchy = \"/\"\nngram = 3\n";
    let (setup, memory) = small_memory_pool();
    let mut de = create_on_memory(setup, &memory);
    de.install_ontology_module(parse(PATHS).unwrap(), SYNC).unwrap();
    let key = de.engine.resolve_tag_name("unix-path").unwrap();
    let mut objects = Vec::new();
    for index in 0..path_count {
        let oid = de.create_object(BUFFERED).unwrap();
        de.set_attr(oid, key, Value::Text(format!("tree/dir{:03}/file{index:05}", index % 50)), BUFFERED).unwrap();
        objects.push(oid);
    }
    de.checkpoint().unwrap();
    drop(de);

    let de = open_on_memory(&memory);
    de.primary_device.clear();
    let misses_before = de.primary_device.stats().misses;
    let node = de.engine.terms.term_id_of(key, &Value::Text("tree/dir017/file00117".into())).unwrap().unwrap();
    assert_eq!(de.engine.terms.term_objects(node).unwrap().unwrap().min(), Some(objects[117].to_u64()));
    de.primary_device.stats().misses - misses_before
}

#[test]
fn resolving_a_path_reads_no_more_blocks_in_a_pool_of_many_paths() {
    let few = blocks_read_resolving_a_path(200);
    let many = blocks_read_resolving_a_path(4_000);
    assert!(few > 0, "the cache was cleared");
    assert_eq!(many, few, "blocks read with 4000 paths, with 200");
}

#[test]
fn record_fields_and_system_labels_are_the_core_s_alone_and_never_asserted() {
    let mut engine = core_engine("[module]\nid = \"plain\"\nversion = \"1.0.0\"\nname = \"Plain\"\n");
    let object_label = engine.resolve_tag_name("_object").unwrap();
    let size = engine.resolve_tag_name("size").unwrap();
    let oid = engine.create_object().unwrap();
    assert!(engine.terms.has(object_label, oid), "a live object is `_object`");
    assert!(matches!(
        engine.add_tag(oid, object_label),
        Err(EngineError::Ontology(mimisbrunnr_ontology::OntologyError::EngineDerived(_)))
    ));
    assert!(matches!(engine.set_attr(oid, size, Value::Int(3)), Err(EngineError::Ontology(mimisbrunnr_ontology::OntologyError::EngineDerived(_)))));
    engine.delete_object(oid).unwrap();
    assert!(!engine.terms.has(object_label, oid), "a tombstone leaves `_object`");

    let mut impostor = mimisbrunnr_ontology::core_module().unwrap();
    impostor.module.id = "impostor".into();
    impostor.module.uid = mimisbrunnr_ontology::module_uid("impostor");
    let impostor = impostor.sealed().unwrap();
    assert!(matches!(
        engine.install_compiled_module(impostor, "user"),
        Err(EngineError::Ontology(mimisbrunnr_ontology::OntologyError::ReservedTag(_)))
    ));
}
