//! [`Engine`] — central in-memory state holder (SPECIFICATION-DESIGN§15).
//!
//! Owns every in-memory mirror (object table, all five
//! indices, ontology state, subscriptions, path contexts, oplog) plus the
//! HLC clock and the transform pipeline configuration. Mutations land in the
//! mirrors first; the durable WAL append happens at the [`crate::DiskEngine`]
//! layer.

use std::collections::BTreeMap;

use mimisbrunnr_index::{ChunkIndex, ForwardEntry, ForwardIndex, SequenceIndex, TermIndex, TreeRegions};
use mimisbrunnr_meta::{
    BackpointerTable, ExtentLocator, OBJECT_RECORD_SIZE, ObjectRecord, ObjectTable,
};
use mimisbrunnr_ontology::{
    ClosureTables, CompiledModule, ConstraintViolation, DEFAULT_INSTALLER, Derived, InstallResult, OntologyModule, OntologyState,
    ScrubPolicy, Term, ValueRule,
};
use mimisbrunnr_query::QueryExecutor;
use mimisbrunnr_storage::{BtreeKind, BucketAllocEntry, BucketAllocTable, BucketKind, FreespaceLru, JournalPin};
use mimisbrunnr_transform::{TransformPipeline, TransformResult};
use mimisbrunnr_types::{
    Assertion, ChangeInterest, ChunkParams, ChunkingAlgo, DiskId, NodeId, ObjectId, ObjectState, Query, RecordField, SubscriptionId, SystemLabel, TagId,
    TagOrigin, TagSemantics, Value, ValueType,
};

/// The record of an object created, live, at `created_ns`, with no content yet.
fn live_record(created_ns: i64) -> ObjectRecord {
    let mut record = ObjectRecord::new();
    record.set_state(ObjectState::Active);
    record.created_ns = created_ns;
    record.modified_ns = created_ns;
    record.state_ns = created_ns;
    record
}

/// What forcing a blocked upgrade change does to the tag's assertions.
enum Forced {
    /// A carried tag goes: it leaves every object.
    Remove,
    /// The key's values are re-added as values of the type, those that do not convert
    /// dropped; also a `hierarchy` change, whose values re-add under the new paths.
    Convert(ValueType),
    /// An `ngram` change: the values are posted under the new grams.
    Regram,
    /// Any other change (`what`): the assertions leave every object.
    Drop(&'static str),
}

/// `value` as a value of type `to`, when it parses as one (`"42"` → 42, a number → its text).
fn convert(value: &Value, to: ValueType) -> Option<Value> {
    if value_type_of(value) == to {
        return Some(value.clone());
    }
    let text = match value {
        Value::Text(text) => text.clone(),
        Value::Int(number) | Value::Timestamp(number) => number.to_string(),
        Value::Float(number) => number.to_string(),
        Value::Blob(bytes) => String::from_utf8(bytes.clone()).ok()?,
    };
    match to {
        ValueType::Text => Some(Value::Text(text)),
        ValueType::Int => text.parse().ok().map(Value::Int),
        ValueType::Timestamp => text.parse().ok().map(Value::Timestamp),
        ValueType::Float => text.parse().ok().map(Value::Float),
        ValueType::Blob => Some(Value::Blob(text.into_bytes())),
    }
}

/// The value of record field `field` of `record`, `entry` being its forward entry.
fn record_field_value(record: &ObjectRecord, entry: Option<&ForwardEntry>, field: RecordField) -> Value {
    match field {
        RecordField::Size => Value::Int(i64::try_from(record.length).unwrap_or(i64::MAX)),
        RecordField::Created => Value::Timestamp(record.created_ns),
        RecordField::Modified => Value::Timestamp(record.modified_ns),
        RecordField::Changed => {
            let retagged = entry.map_or(i64::MIN, |entry| entry.modified_ns);
            Value::Timestamp(record.modified_ns.max(record.state_ns).max(retagged))
        }
    }
}

/// The value type `value` is of.
fn value_type_of(value: &Value) -> ValueType {
    match value {
        Value::Text(_) => ValueType::Text,
        Value::Int(_) => ValueType::Int,
        Value::Float(_) => ValueType::Float,
        Value::Timestamp(_) => ValueType::Timestamp,
        Value::Blob(_) => ValueType::Blob,
    }
}
use mimisbrunnr_unix::PathProjection;
use mimisbrunnr_watch::{Retention, SubscriptionEngine};
use roaring::RoaringTreemap;

use crate::{BlockedReport, EngineError, IndexNode, OpKind, OpLog, clock::HybridClock, oplog::DEFAULT_OPLOG_CAPACITY};

/// Result of [`Engine::write_blob`]: the post-transform metadata. The engine
/// itself does not own the blob bytes — those land in
/// [`crate::DiskEngine::blobs`].
#[derive(Debug, Clone)]
pub struct BlobWriteResult {
    pub content_hash: [u8; 32],
    pub original_size: u64,
    pub stored_size: u64,
    /// Post-transform bytes (compressed / padded / encrypted as configured).
    pub data: Vec<u8>,
    /// How the content is to be cut ([`Engine::chunking_for`]); `None` is one extent.
    // TODO(BLOB4): the write cuts the content by it.
    pub chunking: Option<ChunkParams>,
}

/// The rules an ontology holds, compared before and after a change to it.
struct RulesInForce {
    implications: std::collections::BTreeSet<(TagId, TagId)>,
    value_rules: Vec<ValueRule>,
}

/// In-memory engine state.
pub struct Engine {
    pub object_table: ObjectTable,
    /// Backpointer table — METADATA-DESIGN§2.2. Snapshot-agnostic. The engine
    /// doesn't drive backpointer mutations yet (ENGINE5), but
    /// the field is present so the empty table round-trips through
    /// commit / load against its dedicated B+ tree region.
    /// TODO(ENGINE5): populate on every blob / chunk write.
    pub backpointer_table: BackpointerTable,
    /// Each disk's bucket alloc table by `disk_id` (ALLOCATION-DESIGN§1.2); a disk nothing was
    /// allocated on has none. Checkpoints allocate the named trees' regions from the primary
    /// disk's; copy GC in RECONCILE3.
    pub bucket_alloc: BTreeMap<DiskId, BucketAllocTable>,
    /// Freespace LRU — ALLOCATION-DESIGN§1.4. Pool-scoped; the per-disk
    /// split is ALLOCATION5. The engine doesn't drive LRU mutations today
    /// (ALLOCATION5), but having the field lets the empty table
    /// round-trip through commit / load against its dedicated B+ tree
    /// region.
    /// TODO(ALLOCATION5): live allocator integration —
    /// "scan band 0" foreground fast path, lazy reband on 8-sector
    /// boundary, copygc producer.
    pub freespace_lru: FreespaceLru,
    pub forward_index: ForwardIndex,
    /// Term dictionary, term table and postings (INDEX-DESIGN§3–§4).
    pub terms: TermIndex,
    /// Order of ordered and ranked collections (INDEX-DESIGN§3.3).
    pub sequences: SequenceIndex,
    pub chunk_index: ChunkIndex,
    pub ontology: OntologyState,
    /// Closure tables of the ontology's rules (INDEX-DESIGN§2.4); derived,
    /// rebuilt at mount and when the rules change.
    pub closures: ClosureTables,
    /// The `rules_epoch` the closure tables were built at.
    closures_epoch: u64,
    /// How many times the closure tables were built.
    pub closure_builds: u64,
    /// How many forward entries rule changes read to rework postings.
    pub rework_entry_reads: u64,
    /// The system labels the core ontology declares, derived from the record.
    system_labels: Vec<(TagId, SystemLabel)>,
    /// The record fields the core ontology declares, inputs of `Bucket` rules.
    record_fields: Vec<(TagId, RecordField)>,
    /// The key options last given to the term index; `None` before the first, at mount.
    applied_key_options: Option<std::collections::BTreeMap<TagId, mimisbrunnr_types::KeyOptions>>,
    pub subscriptions: SubscriptionEngine,
    pub unix_paths: PathProjection,
    pub oplog: OpLog,
    pub clock: HybridClock,
    pub node_id: NodeId,
    pub transform: TransformPipeline,
    /// Monotonic local sequence counter for newly minted ObjectIds.
    next_oid_local: u64,
    /// LSN of the most recently *replayed* WAL entry — used to make replay
    /// idempotent. Live mutations don't bump this (they go through the
    /// `record_*` helpers in `DiskEngine` instead).
    pub last_applied_lsn: u64,
    /// The pool's default chunking (POOL-DESIGN§1.2): what applies when neither the
    /// ontology nor a placement rule resolves the chunking axis (SPECIFICATION-DESIGN§3.5).
    pub default_chunking: ChunkParams,
    /// Objects at most this many bytes are one chunk, never cut.
    pub default_chunking_threshold: u64,
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("node_id", &self.node_id)
            .field("next_oid_local", &self.next_oid_local)
            .field("last_applied_lsn", &self.last_applied_lsn)
            .field("object_count", &self.object_table.len())
            .field("oplog_len", &self.oplog.len())
            .finish_non_exhaustive()
    }
}

impl Engine {
    /// New empty engine attributing all events to `node_id`.
    pub fn new(node_id: NodeId) -> Self {
        Self {
            object_table: ObjectTable::new(),
            backpointer_table: BackpointerTable::new(),
            bucket_alloc: BTreeMap::new(),
            freespace_lru: FreespaceLru::new(),
            forward_index: ForwardIndex::new(),
            terms: TermIndex::new(),
            sequences: SequenceIndex::new(),
            chunk_index: ChunkIndex::new(),
            ontology: OntologyState::new(),
            closures: ClosureTables::default(),
            closures_epoch: 0,
            closure_builds: 0,
            rework_entry_reads: 0,
            system_labels: Vec::new(),
            record_fields: Vec::new(),
            applied_key_options: None,
            subscriptions: SubscriptionEngine::new(),
            unix_paths: PathProjection::new(),
            oplog: OpLog::new(DEFAULT_OPLOG_CAPACITY),
            clock: HybridClock::new(node_id),
            node_id,
            transform: TransformPipeline::passthrough(),
            next_oid_local: 1,
            last_applied_lsn: 0,
            default_chunking: ChunkParams { algo: ChunkingAlgo::None, ..ChunkParams::default() },
            default_chunking_threshold: 0,
        }
    }

    /// How `oid`'s content of `length` bytes is cut (SPECIFICATION-DESIGN§3.5): the chunking
    /// its tags' storage policy resolves, else the pool's default; `None` when that is no
    /// chunking or the content is at most the pool's threshold.
    // TODO(POOL4): a placement rule's `Chunk` between the ontology's and the pool's.
    pub fn chunking_for(&self, oid: ObjectId, length: u64) -> Result<Option<ChunkParams>, EngineError> {
        if length <= self.default_chunking_threshold {
            return Ok(None);
        }
        let direct = self.forward_index.direct_tags(oid)?;
        let default = mimisbrunnr_types::StoragePolicy { chunking: Some(self.default_chunking), ..Default::default() };
        let policy = self.ontology.resolve_policy(&direct, &default);
        Ok(policy.chunking.filter(|params| params.algo != ChunkingAlgo::None))
    }

    /// Override the transform pipeline (compression / encryption choice). The
    /// default is [`TransformPipeline::passthrough`].
    pub fn set_transform(&mut self, pipeline: TransformPipeline) {
        self.transform = pipeline;
    }

    // ----------------------------------------------------------------------
    // Mutation API. Each call updates the mirrors *and* the in-memory oplog;
    // WAL append is the DiskEngine's job.
    // ----------------------------------------------------------------------

    /// Allocate a fresh `ObjectId` and insert an Active `ObjectRecord`.
    pub fn create_object(&mut self) -> Result<ObjectId, EngineError> {
        let local = self.next_oid_local;
        self.next_oid_local = self.next_oid_local.saturating_add(1);
        let oid = ObjectId::from_parts(self.node_id, local);

        let ts = self.clock.now();
        self.object_table.insert(oid.to_u64(), live_record(ts.physical_ns));
        // The record's labels: `_object` from birth.
        self.repost(oid, Derived::default())?;

        // Engine-level oplog. LSN 0 — DiskEngine overwrites with the WAL LSN
        // when persisted.
        self.oplog
            .record(OpKind::CreateObject { oid }, 0, ts);

        // Subscription hook: object birth.
        self.subscriptions
            .on_object_created(oid, 0, ts.physical_ns);
        Ok(oid)
    }

    /// Delete `oid`: tombstone the record, drop assertions from every index,
    /// emit subscription hooks. Per SPECIFICATION-DESIGN§7 the ID is **never** reused.
    pub fn delete_object(&mut self, oid: ObjectId) -> Result<(), EngineError> {
        self.delete_with_parts(oid).map(|_| ())
    }

    /// Delete `oid` and its parts through composite edges, transitively, parts first; each
    /// deletion is its own `DeleteObject`. Returns the deleted objects in order.
    pub fn delete_with_parts(&mut self, oid: ObjectId) -> Result<Vec<ObjectId>, EngineError> {
        if self.object_table.get(oid.to_u64()).is_none() {
            return Err(EngineError::ObjectNotFound(oid));
        }
        let mut deleted = self.parts_of(oid)?;
        deleted.push(oid);
        for doomed in &deleted {
            self.delete_one(*doomed)?;
        }
        Ok(deleted)
    }

    fn delete_one(&mut self, oid: ObjectId) -> Result<(), EngineError> {
        let raw = oid.to_u64();
        if self.object_table.get(raw).is_none() {
            return Err(EngineError::ObjectNotFound(oid));
        }
        let ts = self.clock.now();
        // Drop from indices while the record still says what was posted (`_object`).
        self.remove_postings(oid)?;
        let _ = self.forward_index.remove_object(oid);
        let rec = self.object_table.get_mut(raw).ok_or(EngineError::ObjectNotFound(oid))?;
        rec.set_state(ObjectState::Tombstoned);
        rec.state_ns = ts.physical_ns;

        self.oplog
            .record(OpKind::DeleteObject { oid }, 0, ts);
        self.subscriptions
            .on_object_deleted(oid, 0, ts.physical_ns);
        Ok(())
    }

    // ----------------------------------------------------------------------
    // Direct terms and the postings they imply (INDEX-DESIGN§2.4).
    // ----------------------------------------------------------------------

    /// What the rules derive for `oid` from its direct tags and values (INDEX-DESIGN§2.4):
    /// every tag it has, and the attribute values it has by derivation only.
    fn derived_of(&self, oid: ObjectId) -> Result<Derived, EngineError> {
        let entry = self.forward_index.entry(oid)?;
        self.derive_object(&self.closures, oid, entry.as_deref())
    }

    /// What `closures` derive for `oid` from the direct terms of `entry` and its record:
    /// the record fields a `Bucket` reads feed the rules, and the system labels follow the
    /// record (INDEX-DESIGN§2.4).
    fn derive_object(&self, closures: &ClosureTables, oid: ObjectId, entry: Option<&ForwardEntry>) -> Result<Derived, EngineError> {
        let record = self.object_table.get(oid.to_u64());
        let tags = entry.into_iter().flat_map(|entry| entry.tags.iter().copied());
        let mut derived = if closures.has_value_rules() {
            let mut direct = Vec::new();
            for term_id in entry.into_iter().flat_map(|entry| entry.terms.iter()) {
                direct.extend(self.terms.term(*term_id)?);
            }
            let mut inputs = direct.clone();
            if let Some(record) = record {
                for (tag, field) in &self.record_fields {
                    inputs.push((*tag, record_field_value(record, entry, *field)));
                }
            }
            let mut derived = closures.derive(tags, &inputs);
            derived.values.retain(|value| !direct.contains(value));
            derived
        } else {
            Derived { tags: closures.closure(tags), values: Vec::new() }
        };
        if let Some(record) = record {
            for (tag, label) in &self.system_labels {
                let holds = match label {
                    SystemLabel::Object => record.state().is_ok_and(|state| state == ObjectState::Active),
                    SystemLabel::PresenceRemote => record.remote().is_some(),
                    // TODO(BLOB9): streams; nothing is open while writes are whole.
                    SystemLabel::Writing => false,
                };
                if holds {
                    derived.tags.insert(*tag);
                }
            }
        }
        Ok(derived)
    }

    /// The term ids `oid` holds: its direct terms and the values it has by derivation.
    fn held_terms(&self, oid: ObjectId) -> Result<Vec<u64>, EngineError> {
        let direct: Vec<u64> = self.forward_index.entry(oid)?.map(|entry| entry.terms.iter().copied().collect()).unwrap_or_default();
        self.held_with(direct, &self.derived_of(oid)?)
    }

    /// `direct` and the term ids of the values `derived` holds.
    fn held_with(&self, mut direct: Vec<u64>, derived: &Derived) -> Result<Vec<u64>, EngineError> {
        for (key, value) in &derived.values {
            direct.extend(self.terms.term_id_of(*key, value)?);
        }
        Ok(direct)
    }

    /// Post `oid` under term `term_id` and the roll-ups above it, derived terms too
    /// (INDEX-DESIGN§2.4).
    fn post_term(&mut self, oid: ObjectId, term_id: u64) -> Result<(), EngineError> {
        self.terms.add_posting(term_id, oid)?;
        for rollup in self.terms.rollups_covering(term_id)? {
            self.terms.add_rollup_posting(&rollup, oid)?;
        }
        Ok(())
    }

    /// Unpost `oid` from term `term_id` and the roll-ups above it no term of `held` lies
    /// under.
    fn unpost_term(&mut self, oid: ObjectId, term_id: u64, held: &[u64]) -> Result<(), EngineError> {
        self.terms.remove_posting(term_id, oid)?;
        let mut kept = std::collections::BTreeSet::new();
        for other in held {
            kept.extend(self.terms.rollups_covering(*other)?);
        }
        for rollup in self.terms.rollups_covering(term_id)? {
            if !kept.contains(&rollup) {
                self.terms.remove_rollup_posting(&rollup, oid)?;
            }
        }
        Ok(())
    }

    /// Post what `oid` derives now and unpost what it derived as `before` and no longer
    /// holds.
    fn repost(&mut self, oid: ObjectId, before: Derived) -> Result<(), EngineError> {
        let direct: Vec<u64> = self.forward_index.entry(oid)?.map(|entry| entry.terms.iter().copied().collect()).unwrap_or_default();
        let after = self.derived_of(oid)?;
        self.repost_between(oid, before, after, direct)
    }

    /// Move `oid`'s postings from what it derived as `before` to `after`, `direct` being
    /// its direct terms.
    fn repost_between(&mut self, oid: ObjectId, before: Derived, after: Derived, direct: Vec<u64>) -> Result<(), EngineError> {
        for tag in after.tags.difference(&before.tags) {
            self.terms.add_tag_member(*tag, oid)?;
        }
        for tag in before.tags.difference(&after.tags) {
            self.terms.remove_tag_member(*tag, oid)?;
        }
        for (key, value) in &after.values {
            if !before.values.iter().any(|(old_key, old)| old_key == key && old == value) {
                let term_id = self.terms.intern(*key, value)?;
                self.post_term(oid, term_id)?;
            }
        }
        let mut lost = Vec::new();
        for (key, value) in &before.values {
            if !after.values.iter().any(|(new_key, new)| new_key == key && new == value) {
                lost.extend(self.terms.term_id_of(*key, value)?);
            }
        }
        if !lost.is_empty() {
            let held = self.held_with(direct, &after)?;
            for term_id in lost.into_iter().filter(|term_id| !held.contains(term_id)) {
                self.unpost_term(oid, term_id, &held)?;
            }
        }
        Ok(())
    }

    /// Add direct tag `tag` and post what it newly derives. Returns whether it was new.
    fn apply_add_tag(&mut self, oid: ObjectId, tag: TagId, modified_ns: i64) -> Result<bool, EngineError> {
        let before = self.derived_of(oid)?;
        if !self.forward_index.add_tag(oid, tag, modified_ns)? {
            return Ok(false);
        }
        self.repost(oid, before)?;
        Ok(true)
    }

    /// Remove direct tag `tag` and unpost what nothing the object keeps derives. Returns
    /// whether it was direct.
    fn apply_remove_tag(&mut self, oid: ObjectId, tag: TagId, modified_ns: i64) -> Result<bool, EngineError> {
        let before = self.derived_of(oid)?;
        if !self.forward_index.remove_tag(oid, tag, modified_ns)? {
            return Ok(false);
        }
        self.leave_collection(oid, u64::from(tag.raw()))?;
        self.repost(oid, before)?;
        Ok(true)
    }

    /// Add direct attribute or relation term `term_id`, its posting and what it newly
    /// derives.
    fn apply_add_term(&mut self, oid: ObjectId, term_id: u64, modified_ns: i64) -> Result<bool, EngineError> {
        let before = self.derived_of(oid)?;
        if !self.forward_index.add_term(oid, term_id, modified_ns)? {
            return Ok(false);
        }
        self.post_term(oid, term_id)?;
        self.repost(oid, before)?;
        Ok(true)
    }

    /// Remove direct attribute or relation term `term_id`, its posting unless the rules
    /// still derive it, and what nothing the object keeps derives.
    fn apply_remove_term(&mut self, oid: ObjectId, term_id: u64, modified_ns: i64) -> Result<bool, EngineError> {
        let before = self.derived_of(oid)?;
        let removed = self.forward_index.remove_term(oid, term_id, modified_ns)?;
        if removed {
            self.leave_collection(oid, term_id)?;
            let held = self.held_terms(oid)?;
            if !held.contains(&term_id) {
                self.unpost_term(oid, term_id, &held)?;
            }
            self.repost(oid, before)?;
        }
        Ok(removed)
    }

    /// Drop `oid`'s place in collection `term_id`: its order slot names the
    /// one sequence key to remove.
    fn leave_collection(&mut self, oid: ObjectId, term_id: u64) -> Result<(), EngineError> {
        if let Some(order) = self.forward_index.remove_order_slot(oid, term_id)? {
            self.sequences.remove(term_id, order, oid)?;
        }
        Ok(())
    }

    /// Whether `oid` carries `term_id` directly, as a tag or another term.
    fn carries_directly(&self, oid: ObjectId, term_id: u64) -> Result<bool, EngineError> {
        Ok(self.forward_index.entry(oid)?.is_some_and(|entry| match u32::try_from(term_id) {
            Ok(tag) => entry.tags.contains(&TagId::new(tag)),
            Err(_) => entry.terms.contains(&term_id),
        }))
    }

    /// Place `oid` at `order` in collection `term_id`, moving its one
    /// sequence key (INDEX-DESIGN§3.3).
    pub(crate) fn apply_set_order(&mut self, oid: ObjectId, term_id: u64, order: u64) -> Result<(), EngineError> {
        if !self.is_sequenced(term_id)? {
            return Err(EngineError::NotSequenced { term_id });
        }
        if !self.carries_directly(oid, term_id)? {
            return Err(EngineError::NotInCollection { oid, term_id });
        }
        if let Some(previous) = self.forward_index.set_order_slot(oid, term_id, order)? {
            self.sequences.remove(term_id, previous, oid)?;
        }
        self.sequences.insert(term_id, order, oid);
        Ok(())
    }

    /// Whether `term_id` — a label, or a value of an attribute key — has the ordered or
    /// ranked flavour, and so keeps a sequence (INDEX-DESIGN§3.3).
    fn is_sequenced(&self, term_id: u64) -> Result<bool, EngineError> {
        let tag = match u32::try_from(term_id) {
            Ok(tag) => TagId::new(tag),
            Err(_) => match self.terms.term(term_id)? {
                Some((key, _)) => key,
                None => return Ok(false),
            },
        };
        Ok(self.ontology.tags.get(&tag).is_some_and(|def| def.collection.is_sequenced()))
    }

    /// Take every value of single-valued `key` but `keep` off `oid`, as `SetAttr` on such
    /// a key does in the same mutation, on replay too. Returns how many it took.
    fn replace_single_value(&mut self, oid: ObjectId, key: TagId, keep: u64, modified_ns: i64) -> Result<u16, EngineError> {
        if !self.ontology.tags.get(&key).is_some_and(|def| def.key_options.single) {
            return Ok(0);
        }
        let held: Vec<u64> = self.forward_index.entry(oid)?.map(|entry| entry.terms.iter().copied().collect()).unwrap_or_default();
        let mut others = Vec::new();
        for term_id in held {
            if term_id != keep && self.terms.term(term_id)?.is_some_and(|(term_key, _)| term_key == key) {
                others.push(term_id);
            }
        }
        let mut taken = 0;
        for term_id in others {
            taken += u16::from(self.apply_remove_term(oid, term_id, modified_ns)?);
        }
        Ok(taken)
    }

    /// Respace `term_id` at 2²⁰ intervals and rewrite the order slots it moves.
    pub(crate) fn apply_renumber(&mut self, term_id: u64) -> Result<(), EngineError> {
        for (oid, order) in self.sequences.renumber(term_id)? {
            self.forward_index.set_order_slot(oid, term_id, order)?;
        }
        Ok(())
    }

    /// Place `oid` at `order` in collection `term_id`: a position for an
    /// ordered collection, an encoded score for a ranked one.
    pub fn set_order(&mut self, oid: ObjectId, term_id: u64, order: u64) -> Result<(), EngineError> {
        if self.object_table.get(oid.to_u64()).is_none() {
            return Err(EngineError::ObjectNotFound(oid));
        }
        self.apply_set_order(oid, term_id, order)?;
        let ts = self.clock.now();
        self.oplog.record(OpKind::SetOrder { oid, term_id, order }, 0, ts);
        Ok(())
    }

    /// Respace collection `term_id`.
    pub fn renumber_sequence(&mut self, term_id: u64) -> Result<(), EngineError> {
        self.apply_renumber(term_id)?;
        let ts = self.clock.now();
        self.oplog.record(OpKind::RenumberSequence { term_id }, 0, ts);
        Ok(())
    }

    /// The position after the last member of ordered collection `term_id`.
    pub fn append_order(&mut self, term_id: u64) -> Result<Option<u64>, EngineError> {
        Ok(self.sequences.next_append_order(term_id)?)
    }

    /// The midpoint between `after` and `before` (either absent at an end)
    /// in ordered collection `term_id`, read from their order slots; `None`
    /// when they are adjacent and the collection needs renumbering first.
    pub fn order_between(&self, term_id: u64, after: Option<ObjectId>, before: Option<ObjectId>) -> Result<Option<u64>, EngineError> {
        let low = match after {
            Some(oid) => self.forward_index.order_slot(oid, term_id)?,
            None => Some(0),
        };
        let Some(low) = low else { return Ok(None) };
        let high = match before {
            Some(oid) => self.forward_index.order_slot(oid, term_id)?,
            None => low.checked_add(2 * mimisbrunnr_index::SEQUENCE_SPACING),
        };
        Ok(high.and_then(|high| (high > low + 1).then(|| low + (high - low) / 2)))
    }

    /// Drop `oid` from the postings of every term of its closure.
    fn remove_postings(&mut self, oid: ObjectId) -> Result<(), EngineError> {
        let orders: Vec<(u64, u64)> =
            self.forward_index.entry(oid)?.map(|entry| entry.orders.iter().map(|(term, order)| (*term, *order)).collect()).unwrap_or_default();
        for (term_id, order) in orders {
            self.sequences.remove(term_id, order, oid)?;
        }
        let tags = self.derived_of(oid)?.tags;
        let terms = self.held_terms(oid)?;
        for tag in tags {
            self.terms.remove_tag_member(tag, oid)?;
        }
        for term_id in terms {
            self.terms.remove_posting(term_id, oid)?;
            for rollup in self.terms.rollups_covering(term_id)? {
                self.terms.remove_rollup_posting(&rollup, oid)?;
            }
        }
        Ok(())
    }

    /// Rebuild the closure tables from the ontology's rules, and give the term index the
    /// keys' options.
    pub fn refresh_closures(&mut self) -> Result<(), EngineError> {
        self.build_closures();
        self.refresh_key_options()
    }

    fn build_closures(&mut self) {
        self.closures = ClosureTables::build_with(&self.ontology.dag, &self.ontology.value_rules);
        self.closures_epoch = self.ontology.rules_epoch;
        self.closure_builds += 1;
    }

    /// Give the term index the keys' options, and note the system labels and record fields.
    /// A key whose n-gram length changed since the options last applied has its values
    /// posted under the new grams (ONTOLOGY-DESIGN "Upgrade").
    fn refresh_key_options(&mut self) -> Result<(), EngineError> {
        let key_options: std::collections::BTreeMap<TagId, mimisbrunnr_types::KeyOptions> =
            self.ontology.tags.iter().map(|(tag, def)| (*tag, def.key_options)).collect();
        self.terms.set_key_options(&key_options);
        if let Some(applied) = &self.applied_key_options {
            let regram: Vec<TagId> = key_options
                .iter()
                .filter(|(tag, options)| options.ngram > 0 && applied.get(tag).is_some_and(|before| before.ngram != options.ngram))
                .map(|(tag, _)| *tag)
                .collect();
            for key in regram {
                self.terms.regram(key)?;
            }
        }
        self.applied_key_options = Some(key_options);
        self.system_labels.clear();
        self.record_fields.clear();
        for (tag, def) in &self.ontology.tags {
            match def.semantics {
                TagSemantics::System(label) => self.system_labels.push((*tag, label)),
                TagSemantics::RecordField(field) => self.record_fields.push((*tag, field)),
                _ => {}
            }
        }
        Ok(())
    }

    /// Settle replayed ontology records and, when that rebuilt the ontology,
    /// what depends on it: the postings of replayed rules are reworked as their
    /// install did.
    pub(crate) fn settle_ontology(&mut self) -> Result<(), EngineError> {
        let (epoch, previous) = (self.ontology.rules_epoch, self.rules_in_force());
        self.ontology.settle()?;
        if self.ontology.rules_epoch != epoch {
            self.follow_rules(previous)?;
        }
        Ok(())
    }

    /// The rules in force: every implication and every rule over attribute values.
    fn rules_in_force(&self) -> RulesInForce {
        RulesInForce { implications: self.ontology.dag.edges().collect(), value_rules: self.ontology.value_rules.clone() }
    }

    /// Follow an install, upgrade or removal: when the rules changed since `previous`,
    /// rebuild the closure tables and rework, in this commit, the postings of the objects
    /// holding a new rule's input and of the suspects of a removed rule (INDEX-DESIGN§2.4).
    /// Each reworked object's forward entry is read once.
    fn follow_rules(&mut self, previous: RulesInForce) -> Result<(), EngineError> {
        self.refresh_key_options()?;
        self.subscriptions.refresh_ontology_links(&self.ontology);
        if self.ontology.rules_epoch == self.closures_epoch {
            return Ok(());
        }
        let tables = ClosureTables::build_with(&self.ontology.dag, &self.ontology.value_rules);
        let current = self.rules_in_force();
        let mut affected = RoaringTreemap::new();
        for (from, _) in current.implications.difference(&previous.implications) {
            affected |= self.terms.tag_members(*from)?;
        }
        for rule in current.value_rules.iter().filter(|rule| !previous.value_rules.contains(rule)) {
            affected |= self.rule_inputs(rule)?;
        }
        affected |= self.suspects(&previous, &current, &tables)?;
        let mut changes = Vec::with_capacity(affected.len() as usize);
        for raw in &affected {
            let oid = ObjectId::from_u64(raw);
            let entry = self.forward_index.entry(oid)?.map(std::borrow::Cow::into_owned);
            self.rework_entry_reads += 1;
            let before = self.derive_object(&self.closures, oid, entry.as_ref())?;
            let after = self.derive_object(&tables, oid, entry.as_ref())?;
            changes.push((oid, before, after, entry.map(|entry| entry.terms.into_iter().collect()).unwrap_or_default()));
        }
        self.closures = tables;
        self.closures_epoch = self.ontology.rules_epoch;
        self.closure_builds += 1;
        for (oid, before, after, direct) in changes {
            self.repost_between(oid, before, after, direct)?;
        }
        Ok(())
    }

    /// The live objects: the members of `_object`.
    fn live_objects(&self) -> Result<RoaringTreemap, EngineError> {
        match self.system_labels.iter().find(|(_, label)| *label == SystemLabel::Object) {
            Some((tag, _)) => Ok(self.terms.tag_members(*tag)?),
            None => Ok(RoaringTreemap::new()),
        }
    }

    /// The objects holding the input of value rule `rule`; a constraint derives nothing.
    fn rule_inputs(&self, rule: &ValueRule) -> Result<RoaringTreemap, EngineError> {
        Ok(match rule {
            ValueRule::ImpliesValue { from, .. } => self.terms.tag_members(*from)?,
            ValueRule::ValueImplies { key, value, .. } => self.terms.lookup(*key, value)?,
            // Every live object has every record field.
            ValueRule::Bucket { key, .. } if self.record_fields.iter().any(|(field, _)| field == key) => self.live_objects()?,
            ValueRule::Bucket { key, .. } => self.terms.range(*key, std::ops::Bound::Unbounded, std::ops::Bound::Unbounded)?,
            ValueRule::Requires { .. } | ValueRule::RelationTarget { .. } => RoaringTreemap::new(),
        })
    }

    // ----------------------------------------------------------------------
    // Constraints (ONTOLOGY-DESIGN "Rules and constraints").
    // ----------------------------------------------------------------------

    /// The `Requires` constraints in force.
    fn requires(&self) -> Vec<(&Term, &Term)> {
        self.ontology
            .value_rules
            .iter()
            .filter_map(|rule| match rule {
                ValueRule::Requires { tag, needs } => Some((tag, needs)),
                _ => None,
            })
            .collect()
    }

    /// Whether `key` is an attribute key: as a `Requires` side it matches any value of it.
    fn is_attribute_key(&self, key: TagId) -> bool {
        matches!(self.ontology.tags.get(&key).map(|def| &def.semantics), Some(TagSemantics::Attribute { .. }))
    }

    /// The constraints of `requires` an object with direct tags `tags` and values `values`
    /// violates, by index, checked against its derived closure.
    fn violated(&self, requires: &[(&Term, &Term)], tags: &std::collections::BTreeSet<TagId>, values: &[(TagId, Value)]) -> Vec<usize> {
        let derived = self.closures.derive(tags.iter().copied(), values);
        let held: Vec<&(TagId, Value)> = values.iter().chain(&derived.values).collect();
        let holds = |term: &Term| match term {
            Term::Tag(key) if self.is_attribute_key(*key) => held.iter().any(|(held_key, _)| held_key == key),
            Term::Tag(tag) => derived.tags.contains(tag),
            Term::Value(key, value) => held.iter().any(|(held_key, held_value)| held_key == key && held_value == value),
        };
        requires.iter().enumerate().filter(|(_, (tag, needs))| holds(tag) && !holds(needs)).map(|(index, _)| index).collect()
    }

    /// Fail with [`EngineError::Requires`] when changing `oid`'s direct tags and values by
    /// `change` would make it violate a constraint it did not violate before.
    fn check_requires(
        &self,
        oid: ObjectId,
        change: impl FnOnce(&mut std::collections::BTreeSet<TagId>, &mut Vec<(TagId, Value)>),
    ) -> Result<(), EngineError> {
        let requires = self.requires();
        if requires.is_empty() {
            return Ok(());
        }
        let (mut tags, mut values) = (std::collections::BTreeSet::new(), Vec::new());
        if let Some(entry) = self.forward_index.entry(oid)? {
            tags.extend(entry.tags.iter().copied());
            for term_id in &entry.terms {
                values.extend(self.terms.term(*term_id)?);
            }
        }
        let before = self.violated(&requires, &tags, &values);
        change(&mut tags, &mut values);
        let after = self.violated(&requires, &tags, &values);
        match after.into_iter().find(|index| !before.contains(index)) {
            Some(index) => {
                let (tag, needs) = requires[index];
                Err(EngineError::Requires { oid, tag: self.term_name(tag), needs: self.term_name(needs) })
            }
            None => Ok(()),
        }
    }

    /// Constraint `rule` as a user reads it: `requires tag=… needs=…` or `relation-target
    /// predicate=… needs=…`.
    pub fn constraint_name(&self, rule: &ValueRule) -> String {
        match rule {
            ValueRule::Requires { tag, needs } => format!("requires tag={:?} needs={:?}", self.term_name(tag), self.term_name(needs)),
            ValueRule::RelationTarget { predicate, needs } => format!(
                "relation-target predicate={:?} needs={:?}",
                self.ontology.qualified_name(*predicate),
                self.term_name(needs)
            ),
            other => format!("{other:?}"),
        }
    }

    /// `term` as a user reads it: `name` or `key = value`.
    pub fn term_name(&self, term: &Term) -> String {
        match term {
            Term::Tag(tag) => self.ontology.qualified_name(*tag),
            Term::Value(key, value) => match value {
                Value::Text(text) => format!("{} = {text}", self.ontology.qualified_name(*key)),
                other => format!("{} = {other}", self.ontology.qualified_name(*key)),
            },
        }
    }

    /// The objects holding `term`, by the postings: a label's members, an attribute key's
    /// holders of any value, a value's holders.
    fn holders(&self, term: &Term) -> Result<RoaringTreemap, EngineError> {
        Ok(match term {
            Term::Tag(key) if self.is_attribute_key(*key) => {
                self.terms.range(*key, std::ops::Bound::Unbounded, std::ops::Bound::Unbounded)?
            }
            Term::Tag(tag) => self.terms.tag_members(*tag)?,
            Term::Value(key, value) => self.terms.lookup(*key, value)?,
        })
    }

    /// The violations of the constraints not among `previous`: what installing them reports.
    fn new_constraint_violations(&self, previous: &[ValueRule]) -> Result<Vec<ConstraintViolation>, EngineError> {
        let mut violations = self.constraint_violations()?;
        violations.retain(|violation| !previous.contains(&violation.constraint));
        Ok(violations)
    }

    /// The objects violating each constraint that some object violates: for a `Requires`,
    /// those holding its `tag` and not its `needs`; for a `RelationTarget`, those with an
    /// edge of its predicate to a target without its `needs`. Writes applied from elsewhere
    /// (replay of a peer's or an import's changes) are not checked, and show here.
    pub fn constraint_violations(&self) -> Result<Vec<ConstraintViolation>, EngineError> {
        let mut violations = Vec::new();
        for rule in &self.ontology.value_rules {
            let objects = match rule {
                ValueRule::Requires { tag, needs } => self.holders(tag)? - self.holders(needs)?,
                ValueRule::RelationTarget { predicate, needs } => {
                    let holders = self.holders(needs)?;
                    let mut subjects = RoaringTreemap::new();
                    for (term_id, target) in self.terms.relations_of(*predicate)? {
                        if !holders.contains(target.to_u64())
                            && let Some(members) = self.terms.term_objects(term_id)?
                        {
                            subjects |= members.as_ref();
                        }
                    }
                    subjects
                }
                _ => continue,
            };
            if !objects.is_empty() {
                violations.push(ConstraintViolation { constraint: rule.clone(), objects: objects.iter().map(ObjectId::from_u64).collect() });
            }
        }
        Ok(violations)
    }

    /// Fail when `predicate` is no relation predicate, or when a `RelationTarget` on it
    /// needs what `target` does not hold.
    fn check_relation(&self, oid: ObjectId, predicate: TagId, target: ObjectId) -> Result<(), EngineError> {
        if !self.ontology.is_predicate(predicate) {
            return Err(mimisbrunnr_ontology::OntologyError::NotAPredicate(self.ontology.qualified_name(predicate)).into());
        }
        for rule in &self.ontology.value_rules {
            if let ValueRule::RelationTarget { predicate: constrained, needs } = rule
                && *constrained == predicate
                // shortcut: reads every holder of `needs`; the target's own closure would do.
                && !self.holders(needs)?.contains(target.to_u64())
            {
                return Err(EngineError::RelationTarget {
                    oid,
                    predicate: self.ontology.qualified_name(predicate),
                    target,
                    needs: self.term_name(needs),
                });
            }
        }
        Ok(())
    }

    /// Fail when `tag` is a relation predicate, which names edges, or a record field or system
    /// label, which the engine derives from the record: none is asserted or removed.
    fn check_assertable(&self, tag: TagId) -> Result<(), EngineError> {
        let name = || self.ontology.qualified_name(tag);
        match self.ontology.tags.get(&tag).map(|def| &def.semantics) {
            Some(TagSemantics::Predicate(_)) => Err(mimisbrunnr_ontology::OntologyError::PredicateAsTag(name()).into()),
            Some(TagSemantics::RecordField(_) | TagSemantics::System(_)) => {
                Err(mimisbrunnr_ontology::OntologyError::EngineDerived(name()).into())
            }
            _ => Ok(()),
        }
    }

    /// `oid`'s parts: the objects with a composite edge to it, transitively, parts of parts
    /// first (ONTOLOGY-DESIGN "Relation predicates").
    fn parts_of(&self, oid: ObjectId) -> Result<Vec<ObjectId>, EngineError> {
        let composites: Vec<TagId> = self
            .ontology
            .tags
            .keys()
            .copied()
            .filter(|tag| self.ontology.predicate(*tag).is_some_and(|options| options.composite))
            .collect();
        let mut parts = Vec::new();
        let mut seen = std::collections::BTreeSet::from([oid]);
        let mut pending = vec![(oid, false)];
        while let Some((whole, expanded)) = pending.pop() {
            if expanded {
                if whole != oid {
                    parts.push(whole);
                }
                continue;
            }
            pending.push((whole, true));
            for predicate in &composites {
                let Some(term_id) = self.terms.relation_term_id(*predicate, whole)? else { continue };
                let Some(members) = self.terms.term_objects(term_id)? else { continue };
                for part in members.iter().map(ObjectId::from_u64) {
                    if seen.insert(part) {
                        pending.push((part, false));
                    }
                }
            }
        }
        Ok(parts)
    }

    /// The objects that may lose a term with the rules of `previous` not in `current`
    /// (INDEX-DESIGN§2.4 "Removing a rule"): a removed rule's input holders, less those
    /// reaching its tag through a tag `tables` still imply it from. A tag a removed rule
    /// derives, or one above it, keeps no one: its postings may hold objects about to
    /// lose it.
    fn suspects(&self, previous: &RulesInForce, current: &RulesInForce, tables: &ClosureTables) -> Result<RoaringTreemap, EngineError> {
        let removed_rules: Vec<&ValueRule> = previous.value_rules.iter().filter(|rule| !current.value_rules.contains(rule)).collect();
        let removed_implications: Vec<(TagId, TagId)> = previous.implications.difference(&current.implications).copied().collect();
        let mut tainted = std::collections::BTreeSet::new();
        let derived_tags = removed_implications.iter().map(|(_, to)| *to).chain(removed_rules.iter().filter_map(|rule| match rule {
            ValueRule::ValueImplies { to: mimisbrunnr_ontology::Term::Tag(to), .. } => Some(*to),
            _ => None,
        }));
        for tag in derived_tags {
            tainted.insert(tag);
            tainted.extend(self.closures.ancestors(tag).iter().copied());
        }
        let keep = |tag: TagId| -> Result<RoaringTreemap, EngineError> {
            let mut keep = RoaringTreemap::new();
            for descendant in tables.descendants(tag).iter().filter(|descendant| !tainted.contains(*descendant)) {
                keep |= self.terms.tag_members(*descendant)?;
            }
            Ok(keep)
        };
        let mut suspects = RoaringTreemap::new();
        for (from, to) in removed_implications {
            suspects |= self.terms.tag_members(from)? - keep(to)?;
        }
        for rule in removed_rules {
            suspects |= match rule {
                ValueRule::ValueImplies { to: mimisbrunnr_ontology::Term::Tag(to), .. } => self.rule_inputs(rule)? - keep(*to)?,
                _ => self.rule_inputs(rule)?,
            };
        }
        Ok(suspects)
    }

    /// Remove module `module_id` under scrub policy `policy`: the tags the policy drops
    /// leave every object and the ontology, and what the module's rules alone derived is
    /// withdrawn. Returns the dropped tags and the removals made on objects, as ops.
    pub fn remove_ontology_module(&mut self, module_id: &str, policy: ScrubPolicy) -> Result<(Vec<TagId>, Vec<OpKind>), EngineError> {
        let mut next = self.ontology.clone();
        let dropped = next.scrub(&module_id.to_string(), policy)?;
        self.replace_ontology(next, dropped)
    }

    /// Remove every orphan tag from every object and the ontology (`scrub --orphans`).
    /// Returns the dropped tags and the removals made on objects, as ops.
    pub fn scrub_orphans(&mut self) -> Result<(Vec<TagId>, Vec<OpKind>), EngineError> {
        let mut next = self.ontology.clone();
        let dropped = next.scrub_orphans();
        self.replace_ontology(next, dropped)
    }

    /// Take `dropped` off every object, then make `next` the ontology and follow its rules.
    fn replace_ontology(&mut self, next: OntologyState, dropped: Vec<TagId>) -> Result<(Vec<TagId>, Vec<OpKind>), EngineError> {
        let ts = self.clock.now();
        let mut ops = Vec::new();
        for &tag in &dropped {
            ops.extend(self.strip_tag(tag, ts.physical_ns)?);
        }
        let previous = self.rules_in_force();
        self.ontology = next;
        self.follow_rules(previous)?;
        for op in &ops {
            self.oplog.record(op.clone(), 0, ts);
        }
        Ok((dropped, ops))
    }

    /// How many objects hold `tag`: a label's members, a key's holders of any value, a
    /// predicate's subjects.
    pub fn tag_holder_count(&self, tag: TagId) -> Result<u64, EngineError> {
        Ok(match self.ontology.predicate(tag) {
            Some(_) => {
                let mut subjects = RoaringTreemap::new();
                for (term_id, _) in self.terms.relations_of(tag)? {
                    if let Some(members) = self.terms.term_objects(term_id)? {
                        subjects |= members.as_ref();
                    }
                }
                subjects.len()
            }
            None => self.holders(&Term::Tag(tag))?.len(),
        })
    }

    /// Take `tag` off every object asserting it directly: a label, every value of a key, or
    /// every edge of a predicate. Unchecked against constraints: the tag is going away.
    fn strip_tag(&mut self, tag: TagId, modified_ns: i64) -> Result<Vec<OpKind>, EngineError> {
        let mut ops = Vec::new();
        let semantics = self.ontology.tags.get(&tag).map(|def| def.semantics.clone());
        let mut terms = Vec::new();
        match semantics {
            Some(TagSemantics::Attribute { .. }) => {
                for (value, _) in self.terms.values_of(tag)? {
                    terms.extend(self.terms.term_id_of(tag, &value)?);
                }
            }
            Some(TagSemantics::Predicate(_)) => terms.extend(self.terms.relations_of(tag)?.into_iter().map(|(term_id, _)| term_id)),
            _ => {
                for raw in &self.terms.tag_members(tag)? {
                    let oid = ObjectId::from_u64(raw);
                    if self.apply_remove_tag(oid, tag, modified_ns)? {
                        ops.push(OpKind::RemoveTag { oid, tag });
                    }
                }
            }
        }
        for term_id in terms {
            let holders = self.terms.term_objects(term_id)?.map(std::borrow::Cow::into_owned).unwrap_or_default();
            for raw in &holders {
                let oid = ObjectId::from_u64(raw);
                if self.apply_remove_term(oid, term_id, modified_ns)? {
                    ops.push(OpKind::RemoveAttr { oid, term_id });
                }
            }
        }
        Ok(ops)
    }

    /// Everything `oid` asserts, for display: direct tags, the tags they
    /// imply (`Materialized`), attributes and relations; not the system labels.
    pub fn assertions_of(&self, oid: ObjectId) -> Result<Vec<(Assertion, TagOrigin)>, EngineError> {
        let Some(entry) = self.forward_index.entry(oid)? else {
            return Ok(Vec::new());
        };
        let derived = self.derived_of(oid)?;
        let mut assertions: Vec<(Assertion, TagOrigin)> = derived
            .tags
            .into_iter()
            // The system labels restate the record, shown with it.
            .filter(|tag| !self.system_labels.iter().any(|(label, _)| label == tag))
            .map(|tag| {
                let origin = if entry.tags.contains(&tag) { TagOrigin::Direct } else { TagOrigin::Materialized };
                (Assertion::Tag(tag), origin)
            })
            .collect();
        for term_id in &entry.terms {
            if let Some((key, value)) = self.terms.term(*term_id)? {
                assertions.push((Assertion::Attr { key, value }, TagOrigin::Direct));
            } else if let Some((predicate, target)) = self.terms.relation(*term_id)? {
                assertions.push((Assertion::Relation { predicate, target }, TagOrigin::Direct));
            }
        }
        assertions.extend(derived.values.into_iter().map(|(key, value)| (Assertion::Attr { key, value }, TagOrigin::Materialized)));
        Ok(assertions)
    }

    /// Add direct tag `tag`; the tags it implies are posted with it.
    pub fn add_tag(&mut self, oid: ObjectId, tag: TagId) -> Result<(), EngineError> {
        let raw = oid.to_u64();
        if self.object_table.get(raw).is_none() {
            return Err(EngineError::ObjectNotFound(oid));
        }
        self.check_assertable(tag)?;
        self.check_requires(oid, |tags, _| {
            tags.insert(tag);
        })?;
        let ts = self.clock.now();
        // The record is untouched: the forward entry times assertion changes.
        self.apply_add_tag(oid, tag, ts.physical_ns)?;
        // Watch hook only for the direct tag: implied tags follow from it.
        self.subscriptions
            .on_tag_added(oid, tag, 0, ts.physical_ns);

        self.oplog.record(OpKind::AddTag { oid, tag }, 0, ts);
        Ok(())
    }

    /// Remove direct tag `tag`. Tags it implied stay while another direct tag
    /// implies them; a tag the object has only by implication is not removed.
    pub fn remove_tag(&mut self, oid: ObjectId, tag: TagId) -> Result<(), EngineError> {
        let raw = oid.to_u64();
        if self.object_table.get(raw).is_none() {
            return Err(EngineError::ObjectNotFound(oid));
        }
        self.check_assertable(tag)?;
        self.check_requires(oid, |tags, _| {
            tags.remove(&tag);
        })?;
        let ts = self.clock.now();
        self.apply_remove_tag(oid, tag, ts.physical_ns)?;

        self.subscriptions
            .on_tag_removed(oid, tag, 0, ts.physical_ns);
        self.oplog.record(OpKind::RemoveTag { oid, tag }, 0, ts);
        Ok(())
    }

    /// Add the attribute `(key, value)` as a direct term; on a single-valued key it
    /// replaces the object's other value. A declared attribute key takes values of its
    /// type only.
    pub fn set_attr(
        &mut self,
        oid: ObjectId,
        key: TagId,
        value: Value,
    ) -> Result<(), EngineError> {
        let raw = oid.to_u64();
        if self.object_table.get(raw).is_none() {
            return Err(EngineError::ObjectNotFound(oid));
        }
        self.check_assertable(key)?;
        if let Some(TagSemantics::Attribute { value_type }) = self.ontology.tags.get(&key).map(|def| &def.semantics)
            && value_type_of(&value) != *value_type
        {
            return Err(EngineError::ValueType { key, expected: *value_type });
        }
        let single = self.ontology.tags.get(&key).is_some_and(|def| def.key_options.single);
        self.check_requires(oid, |_, values| {
            if single {
                values.retain(|(held_key, _)| *held_key != key);
            }
            if !values.iter().any(|(held_key, held)| *held_key == key && *held == value) {
                values.push((key, value.clone()));
            }
        })?;
        let ts = self.clock.now();
        let term_id = self.terms.intern(key, &value)?;
        self.apply_add_term(oid, term_id, ts.physical_ns)?;
        self.replace_single_value(oid, key, term_id, ts.physical_ns)?;

        self.subscriptions
            .on_content_changed(oid, 0, ts.physical_ns);
        self.oplog
            .record(OpKind::SetAttr { oid, key, value }, 0, ts);
        Ok(())
    }

    /// Remove the attribute whose term is `term_id` (INDEX-DESIGN§1.2).
    pub fn remove_attr(&mut self, oid: ObjectId, term_id: u64) -> Result<(), EngineError> {
        let raw = oid.to_u64();
        if self.object_table.get(raw).is_none() {
            return Err(EngineError::ObjectNotFound(oid));
        }
        let ts = self.clock.now();
        let Some(removed) = self.terms.term(term_id)? else {
            return Err(mimisbrunnr_index::IndexError::UnknownTerm(term_id).into());
        };
        self.check_requires(oid, |_, values| values.retain(|held| *held != removed))?;
        self.apply_remove_term(oid, term_id, ts.physical_ns)?;

        self.subscriptions
            .on_content_changed(oid, 0, ts.physical_ns);
        self.oplog.record(OpKind::RemoveAttr { oid, term_id }, 0, ts);
        Ok(())
    }

    /// Add a `(predicate, target)` relation.
    pub fn add_relation(
        &mut self,
        oid: ObjectId,
        predicate: TagId,
        target: ObjectId,
    ) -> Result<(), EngineError> {
        let raw = oid.to_u64();
        if self.object_table.get(raw).is_none() {
            return Err(EngineError::ObjectNotFound(oid));
        }
        self.check_relation(oid, predicate, target)?;
        let ts = self.clock.now();
        let term_id = self.terms.intern_relation(predicate, target)?;
        self.apply_add_term(oid, term_id, ts.physical_ns)?;
        self.oplog.record(
            OpKind::AddRelation {
                oid,
                predicate,
                target,
            },
            0,
            ts,
        );
        Ok(())
    }

    /// Remove a `(predicate, target)` relation.
    pub fn remove_relation(
        &mut self,
        oid: ObjectId,
        predicate: TagId,
        target: ObjectId,
    ) -> Result<(), EngineError> {
        let raw = oid.to_u64();
        if self.object_table.get(raw).is_none() {
            return Err(EngineError::ObjectNotFound(oid));
        }
        let ts = self.clock.now();
        if let Some(term_id) = self.terms.relation_term_id(predicate, target)? {
            self.apply_remove_term(oid, term_id, ts.physical_ns)?;
        }
        self.oplog.record(
            OpKind::RemoveRelation {
                oid,
                predicate,
                target,
            },
            0,
            ts,
        );
        Ok(())
    }

    /// Run the configured transform pipeline over `plaintext` and update the
    /// `ObjectRecord` content metadata.
    pub fn write_blob(
        &mut self,
        oid: ObjectId,
        plaintext: &[u8],
    ) -> Result<BlobWriteResult, EngineError> {
        let raw = oid.to_u64();
        if self.object_table.get(raw).is_none() {
            return Err(EngineError::ObjectNotFound(oid));
        }
        let ts = self.clock.now();
        let result: TransformResult = self.transform.apply(plaintext)?;
        let before = self.derived_of(oid)?;
        if let Some(rec) = self.object_table.get_mut(raw) {
            // TODO(BLOB1): the written extent's replicas; the bytes sit in the legacy
            // blob map until then.
            rec.set_extent(&ExtentLocator::default(), 0, result.original_size, result.stored_size, result.content_hash);
            rec.modified_ns = ts.physical_ns;
        }
        // A record field changed: its bucket terms move (INDEX-DESIGN§2.4).
        self.repost(oid, before)?;
        self.subscriptions
            .on_content_changed(oid, 0, ts.physical_ns);
        self.oplog.record(
            OpKind::WriteBlob {
                oid,
                content_hash: result.content_hash,
                size: result.original_size,
            },
            0,
            ts,
        );
        Ok(BlobWriteResult {
            content_hash: result.content_hash,
            original_size: result.original_size,
            stored_size: result.stored_size,
            data: result.data,
            chunking: self.chunking_for(oid, result.original_size)?,
        })
    }

    /// Store `content` (at most [`mimisbrunnr_meta::LOCATOR_SIZE`] bytes) in `oid`'s record (METADATA-DESIGN§1.2
    /// `Inline`); returns its content hash. The caller checks the object's policy sets no
    /// encryption ([`Self::policy_encrypts`]).
    pub fn write_inline(&mut self, oid: ObjectId, content: &[u8]) -> Result<[u8; 32], EngineError> {
        let ts = self.clock.now();
        let content_hash = mimisbrunnr_transform::ContentHasher::new().hash(content);
        self.apply_write_inline(oid, content, content_hash, ts.physical_ns)?;
        self.subscriptions.on_content_changed(oid, 0, ts.physical_ns);
        self.oplog.record(OpKind::WriteInline { oid, content_hash, data: content.to_vec() }, 0, ts);
        Ok(content_hash)
    }

    fn apply_write_inline(&mut self, oid: ObjectId, content: &[u8], content_hash: [u8; 32], modified_ns: i64) -> Result<(), EngineError> {
        let before = self.derived_of(oid)?;
        let record = self.object_table.get_mut(oid.to_u64()).ok_or(EngineError::ObjectNotFound(oid))?;
        if !record.set_inline(content, content_hash) {
            return Err(EngineError::InlineTooLarge(content.len()));
        }
        record.modified_ns = modified_ns;
        // A record field changed: its bucket terms move (INDEX-DESIGN§2.4).
        self.repost(oid, before)
    }

    /// Whether `oid`'s resolved storage policy sets an encryption mode of its own
    /// (SPECIFICATION-DESIGN§3.5), which keeps its content out of the record.
    pub fn policy_encrypts(&self, oid: ObjectId) -> Result<bool, EngineError> {
        let direct = self.forward_index.direct_tags(oid)?;
        let policy = self.ontology.resolve_policy(&direct, &mimisbrunnr_types::StoragePolicy::default());
        Ok(policy.encryption.is_some_and(|mode| mode != mimisbrunnr_types::EncryptionMode::None))
    }

    /// Take an `Inline` object's content out of its record once its policy encrypts it
    /// (METADATA-DESIGN§1.2), leaving it located elsewhere with the same length and hash;
    /// `None` when the content is not inline or the policy sets no encryption.
    pub fn move_out_if_encrypted(&mut self, oid: ObjectId) -> Result<Option<Vec<u8>>, EngineError> {
        if !self.policy_encrypts(oid)? {
            return Ok(None);
        }
        let Some(record) = self.object_table.get(oid.to_u64()) else { return Ok(None) };
        let Some(content) = record.inline_content().map(<[u8]>::to_vec) else { return Ok(None) };
        let (length, content_hash) = (record.length, record.content_hash);
        let Some(record) = self.object_table.get_mut(oid.to_u64()) else { return Ok(None) };
        // TODO(BLOB1): a real extent or packed slot, encrypted as the policy says (ENCRYPTION5).
        record.set_extent(&ExtentLocator::default(), 0, length, length, content_hash);
        Ok(Some(content))
    }

    /// The index changes not yet flushed are journaled at or before `lsn`.
    pub fn note_journaled(&mut self, lsn: u64) {
        self.terms.note_journaled(lsn);
        self.forward_index.note_journaled(lsn);
        self.sequences.note_journaled(lsn);
        self.chunk_index.note_journaled(lsn);
        self.subscriptions.note_journaled(lsn);
    }

    /// The journal pin of `node`'s unflushed changes; the term dictionary's and table's
    /// together for [`IndexNode::Terms`].
    pub fn node_pin(&self, node: IndexNode) -> JournalPin {
        match node {
            IndexNode::Terms => {
                let mut combined = JournalPin::default();
                for pin in self.terms.pins().into_iter().filter(|pin| pin.is_active()) {
                    combined.lsn_min = if combined.is_active() { combined.lsn_min.min(pin.lsn_min) } else { pin.lsn_min };
                    combined.lsn_max = combined.lsn_max.max(pin.lsn_max);
                    combined.count = combined.count.saturating_add(pin.count);
                }
                combined
            }
            IndexNode::Forward => *self.forward_index.pin(),
            IndexNode::Sequences => *self.sequences.pin(),
            IndexNode::Chunks => *self.chunk_index.pin(),
        }
    }

    /// The blocks `node`'s regions hold so far.
    pub(crate) fn node_blocks(&self, node: IndexNode) -> u64 {
        match node {
            IndexNode::Terms => self.terms.region_blocks(),
            IndexNode::Forward => self.forward_index.region_blocks(),
            IndexNode::Sequences => self.sequences.region_blocks(),
            IndexNode::Chunks => self.chunk_index.region_blocks(),
        }
    }

    /// Where each journaled tree lies, those ever written.
    pub(crate) fn journaled_trees(&self) -> Vec<(BtreeKind, TreeRegions)> {
        [
            (BtreeKind::TermDictionary, self.terms.dictionary_regions()),
            (BtreeKind::TermTable, self.terms.table_regions()),
            (BtreeKind::Postings, self.terms.postings_regions()),
            (BtreeKind::Forward, self.forward_index.regions()),
            (BtreeKind::Sequences, self.sequences.regions()),
            (BtreeKind::ChunkIndex, self.chunk_index.regions()),
            (BtreeKind::Subscriptions, self.subscriptions.regions()),
        ]
        .into_iter()
        .filter_map(|(kind, regions)| Some((kind, regions?)))
        .collect()
    }

    /// The journal pins of the index and subscriptions trees' unflushed changes.
    pub fn journal_pins(&self) -> Vec<&JournalPin> {
        let mut pins = self.terms.pins().to_vec();
        pins.extend([self.forward_index.pin(), self.sequences.pin(), self.chunk_index.pin(), self.subscriptions.pin()]);
        pins
    }

    // ----------------------------------------------------------------------
    // Query / read API.
    // ----------------------------------------------------------------------

    /// Evaluate a query against the live indices.
    pub fn query(&self, query: &Query) -> Result<RoaringTreemap, EngineError> {
        let exec = QueryExecutor::new(
            &self.terms,
            &self.forward_index,
            &self.ontology,
        );
        Ok(exec.evaluate(query)?)
    }

    /// Evaluate a query and reconstruct full [`ObjectId`]s.
    pub fn query_full(&self, query: &Query) -> Result<Vec<ObjectId>, EngineError> {
        let exec = QueryExecutor::new(
            &self.terms,
            &self.forward_index,
            &self.ontology,
        );
        Ok(exec.evaluate_full(query)?)
    }

    // ----------------------------------------------------------------------
    // Subscriptions.
    // ----------------------------------------------------------------------

    /// Register a subscription. Computes the initial result via the live
    /// query executor.
    ///
    /// Note (SPECIFICATION-DESIGN§11.3): for arbitrary boolean queries the engine layer is
    /// expected to call `SubscriptionEngine::set_membership` after every
    /// mutation that could change a sub's matched set. The engine leaves this as
    /// a TODO — only `HasTag` clauses get correct live updates.
    /// TODO(SUBSCRIPTION3): re-evaluate boolean queries on every mutation.
    pub fn subscribe(
        &mut self,
        name: String,
        query: Query,
        interest: ChangeInterest,
        retention: Retention,
    ) -> Result<SubscriptionId, EngineError> {
        let initial = {
            let exec = QueryExecutor::new(
                &self.terms,
                &self.forward_index,
                &self.ontology,
            );
            exec.evaluate(&query)?
        };
        let id = self
            .subscriptions
            .register(name, query, interest, retention, initial, 0);
        Ok(id)
    }

    // ----------------------------------------------------------------------
    // Ontology.
    // ----------------------------------------------------------------------

    /// Compile an [`OntologyModule`] and install it for [`DEFAULT_INSTALLER`].
    pub fn install_ontology_module(
        &mut self,
        module: OntologyModule,
    ) -> Result<InstallResult, EngineError> {
        self.install_compiled_module(module.compile()?, DEFAULT_INSTALLER)
    }

    /// Install a compiled module for `installer`. Another version of an installed module
    /// is an upgrade, checked as [`Self::upgrade_ontology_module`] checks it.
    pub fn install_compiled_module(&mut self, compiled: CompiledModule, installer: &str) -> Result<InstallResult, EngineError> {
        self.check_keys_turning_single(&compiled)?;
        let carried = self.carried_removals(&compiled)?;
        let previous = self.rules_in_force();
        let previous_rules = previous.value_rules.clone();
        let mut res = self.ontology.install_compiled_carrying(compiled, installer, &carried)?;
        self.follow_rules(previous)?;
        res.violations = self.new_constraint_violations(&previous_rules)?;
        Ok(res)
    }

    /// Upgrade an installed [`OntologyModule`]. A key it turns single-valued must hold at
    /// most one value on every object; otherwise the upgrade fails naming the objects
    /// that hold several, and changes nothing.
    pub fn upgrade_ontology_module(&mut self, module: OntologyModule) -> Result<InstallResult, EngineError> {
        Ok(self.upgrade_compiled_module(module.compile()?, false)?.0)
    }

    /// Upgrade an installed module to `compiled` (ONTOLOGY-DESIGN "Upgrade"). Blocked
    /// changes fail it with [`EngineError::UpgradeBlocked`], changing nothing, unless
    /// `force`: then a carried tag leaves its objects, a value-type change converts the
    /// values that parse as the new type and drops the rest, a `hierarchy` change re-adds
    /// the key's values under the new paths, an `ngram` change posts them under the new
    /// grams, and any other change drops the tag's assertions. Returns the removals and
    /// additions made on objects, as ops.
    pub fn upgrade_compiled_module(&mut self, compiled: CompiledModule, force: bool) -> Result<(InstallResult, Vec<OpKind>), EngineError> {
        self.check_keys_turning_single(&compiled)?;
        let carried = self.carried_removals(&compiled)?;
        let forced = self.forced_changes(&compiled, &carried)?;
        let previous = self.rules_in_force();
        let previous_rules = previous.value_rules.clone();
        let installer = mimisbrunnr_ontology::DEFAULT_INSTALLER;
        if !force || forced.is_empty() {
            if !forced.is_empty() {
                return Err(EngineError::UpgradeBlocked(self.blocked_reports(&forced)?));
            }
            let mut res = self.ontology.upgrade_compiled(compiled, installer, &carried)?;
            self.follow_rules(previous)?;
            res.violations = self.new_constraint_violations(&previous_rules)?;
            return Ok((res, Vec::new()));
        }
        // Applied to a copy first: a refused upgrade changes no object.
        let mut next = self.ontology.clone();
        let mut res = next.upgrade_compiled_forced(compiled, installer)?;
        let ts = self.clock.now();
        let mut ops = Vec::new();
        let mut readd: Vec<(ObjectId, TagId, Value)> = Vec::new();
        for (tag, change) in &forced {
            if let Forced::Convert(to) = change {
                for (value, _) in self.terms.values_of(*tag)? {
                    let Some(converted) = convert(&value, *to) else { continue };
                    for raw in &self.terms.lookup(*tag, &value)? {
                        readd.push((ObjectId::from_u64(raw), *tag, converted.clone()));
                    }
                }
            }
            if !matches!(change, Forced::Regram) {
                ops.extend(self.strip_tag(*tag, ts.physical_ns)?);
            }
        }
        self.ontology = next;
        self.follow_rules(previous)?;
        for (oid, key, value) in readd {
            let term_id = self.terms.intern(key, &value)?;
            if self.apply_add_term(oid, term_id, ts.physical_ns)? {
                ops.push(OpKind::SetAttr { oid, key, value });
            }
        }
        for op in &ops {
            self.oplog.record(op.clone(), 0, ts);
        }
        res.violations = self.new_constraint_violations(&previous_rules)?;
        Ok((res, ops))
    }

    /// The changes an upgrade to `compiled` blocks, with what forcing each does.
    fn forced_changes(&self, compiled: &CompiledModule, carried: &std::collections::BTreeSet<TagId>) -> Result<Vec<(TagId, Forced)>, EngineError> {
        let mut forced: Vec<(TagId, Forced)> =
            self.ontology.upgrade_removals(compiled).into_iter().filter(|tag| carried.contains(tag)).map(|tag| (tag, Forced::Remove)).collect();
        for (tag, declared) in self.ontology.changed_declarations(compiled)? {
            let existing = &self.ontology.tags[&tag];
            let change = match (&existing.semantics, &declared.semantics) {
                (TagSemantics::Attribute { value_type: before }, TagSemantics::Attribute { value_type: after }) if before != after => {
                    Forced::Convert(*after)
                }
                (before, after) if before != after => Forced::Drop("kind"),
                _ if existing.collection != declared.collection => Forced::Drop("collection flavour"),
                _ if existing.key_options.hierarchy_sep != declared.key_options.hierarchy_sep => {
                    Forced::Convert(match declared.semantics {
                        TagSemantics::Attribute { value_type } => value_type,
                        _ => ValueType::Text,
                    })
                }
                _ => Forced::Regram,
            };
            forced.push((tag, change));
        }
        Ok(forced)
    }

    /// The report of `forced`: per change, its objects, the values that convert or go,
    /// and the `migrate` command that moves its objects first.
    fn blocked_reports(&self, forced: &[(TagId, Forced)]) -> Result<Vec<BlockedReport>, EngineError> {
        let mut reports = Vec::new();
        for (tag, change) in forced {
            let name = self.ontology.qualified_name(*tag);
            let (mut converted, mut dropped) = (0, 0);
            if let Forced::Convert(to) = change {
                for (value, count) in self.terms.values_of(*tag)? {
                    match convert(&value, *to) {
                        Some(_) => converted += count,
                        None => dropped += count,
                    }
                }
            }
            reports.push(BlockedReport {
                change: match change {
                    Forced::Remove => mimisbrunnr_ontology::BlockedChange::RemovesCarriedTag { tag: name.clone() },
                    Forced::Convert(_) => mimisbrunnr_ontology::BlockedChange::ChangesTag { tag: name.clone(), what: "value type or hierarchy" },
                    Forced::Drop(what) => mimisbrunnr_ontology::BlockedChange::ChangesTag { tag: name.clone(), what },
                    Forced::Regram => mimisbrunnr_ontology::BlockedChange::ChangesTag { tag: name.clone(), what: "ngram length" },
                },
                objects: self.tag_holder_count(*tag)?,
                converted,
                dropped,
                plan: format!("mimir ontology migrate {name} --to <tag>"),
            });
        }
        Ok(reports)
    }

    /// Move every object carrying `source` to `target` (`mimir ontology migrate`): a label's
    /// direct holders take `target`, each value of a key moves to `target` converted to its
    /// type, every edge of a predicate moves to `target`; `source` leaves them. Fails, changing
    /// nothing, when the two are of different kinds or a value does not convert. Returns the
    /// changes made, as ops.
    pub fn migrate(&mut self, source: TagId, target: TagId) -> Result<Vec<OpKind>, EngineError> {
        let kind = |tag: TagId| self.ontology.tags.get(&tag).map(|def| def.semantics.clone());
        let (Some(source_kind), Some(target_kind)) = (kind(source), kind(target)) else {
            return Err(EngineError::Ontology(mimisbrunnr_ontology::OntologyError::TagNotFound(source)));
        };
        let (source_name, target_name) = (self.ontology.qualified_name(source), self.ontology.qualified_name(target));
        let mismatch = || EngineError::Migrate { from: source_name.clone(), to: target_name.clone() };
        let ts = self.clock.now();
        let mut ops = Vec::new();
        match (source_kind, target_kind) {
            (TagSemantics::Label, TagSemantics::Label) => {
                for raw in &self.terms.tag_members(source)? {
                    let oid = ObjectId::from_u64(raw);
                    if !self.forward_index.entry(oid)?.is_some_and(|entry| entry.tags.contains(&source)) {
                        continue;
                    }
                    if self.apply_add_tag(oid, target, ts.physical_ns)? {
                        ops.push(OpKind::AddTag { oid, tag: target });
                    }
                    self.apply_remove_tag(oid, source, ts.physical_ns)?;
                    ops.push(OpKind::RemoveTag { oid, tag: source });
                }
            }
            (TagSemantics::Attribute { .. }, TagSemantics::Attribute { value_type }) => {
                let mut moves = Vec::new();
                for (value, _) in self.terms.values_of(source)? {
                    let converted = convert(&value, value_type).ok_or_else(mismatch)?;
                    let term_id = self.terms.term_id_of(source, &value)?.ok_or_else(mismatch)?;
                    moves.push((term_id, converted));
                }
                for (term_id, value) in moves {
                    let holders = self.terms.term_objects(term_id)?.map(std::borrow::Cow::into_owned).unwrap_or_default();
                    let target_term = self.terms.intern(target, &value)?;
                    for oid in holders.iter().map(ObjectId::from_u64) {
                        if !self.forward_index.entry(oid)?.is_some_and(|entry| entry.terms.contains(&term_id)) {
                            continue;
                        }
                        if self.apply_add_term(oid, target_term, ts.physical_ns)? {
                            ops.push(OpKind::SetAttr { oid, key: target, value: value.clone() });
                        }
                        self.apply_remove_term(oid, term_id, ts.physical_ns)?;
                        ops.push(OpKind::RemoveAttr { oid, term_id });
                    }
                }
            }
            (TagSemantics::Predicate(_), TagSemantics::Predicate(_)) => {
                for (term_id, object) in self.terms.relations_of(source)? {
                    let holders = self.terms.term_objects(term_id)?.map(std::borrow::Cow::into_owned).unwrap_or_default();
                    let target_term = self.terms.intern_relation(target, object)?;
                    for oid in holders.iter().map(ObjectId::from_u64) {
                        if self.apply_add_term(oid, target_term, ts.physical_ns)? {
                            ops.push(OpKind::AddRelation { oid, predicate: target, target: object });
                        }
                        self.apply_remove_term(oid, term_id, ts.physical_ns)?;
                        ops.push(OpKind::RemoveRelation { oid, predicate: source, target: object });
                    }
                }
            }
            _ => return Err(mismatch()),
        }
        for op in &ops {
            self.oplog.record(op.clone(), 0, ts);
        }
        Ok(ops)
    }

    /// The tags an upgrade to `compiled` would remove that objects carry: a label with
    /// members, a key with a value on some object.
    fn carried_removals(&self, compiled: &CompiledModule) -> Result<std::collections::BTreeSet<TagId>, EngineError> {
        let mut carried = std::collections::BTreeSet::new();
        for tag in self.ontology.upgrade_removals(compiled) {
            let holds = match self.ontology.tags.get(&tag).map(|def| &def.semantics) {
                Some(mimisbrunnr_types::TagSemantics::Attribute { .. }) => {
                    self.terms.values_of(tag)?.iter().any(|(_, cardinality)| *cardinality > 0)
                }
                _ => self.terms.tag_cardinality(tag)? > 0,
            };
            if holds {
                carried.insert(tag);
            }
        }
        Ok(carried)
    }

    /// Fails with [`EngineError::SeveralValues`] when an object holds several values of a
    /// key `compiled` turns single-valued.
    fn check_keys_turning_single(&self, compiled: &CompiledModule) -> Result<(), EngineError> {
        for key in self.ontology.keys_turning_single(compiled) {
            // shortcut: reads every forward entry; a key's postings would bound it to the
            // key's holders (ONTOLOGY18 measures).
            let mut objects: Vec<ObjectId> = Vec::new();
            for (oid, entry) in self.forward_index.entries()? {
                let mut values = 0;
                for term_id in &entry.terms {
                    values += usize::from(self.terms.term(*term_id)?.is_some_and(|(term_key, _)| term_key == key));
                }
                if values > 1 {
                    objects.push(oid);
                }
            }
            if !objects.is_empty() {
                return Err(EngineError::SeveralValues { key, objects });
            }
        }
        Ok(())
    }

    /// Look up a tag by name.
    pub fn resolve_tag_name(&self, name: &str) -> Option<TagId> {
        self.ontology.names.get(name).copied()
    }

    /// The tag `name` resolves to, or a new ad-hoc label when no tag carries
    /// it; an ambiguous bare name fails, listing its qualified candidates.
    pub fn resolve_or_register_tag(&mut self, name: &str) -> Result<TagId, EngineError> {
        match self.ontology.resolve(name) {
            Err(mimisbrunnr_ontology::OntologyError::UnknownTag(_)) => Ok(self.register_tag(name)),
            resolved => Ok(resolved?),
        }
    }

    /// Register an ad-hoc Label tag (declared by the `local` module) if
    /// absent. Returns the tag's id.
    pub fn register_tag(&mut self, name: &str) -> TagId {
        self.ontology.register_ad_hoc(name)
    }

    // ----------------------------------------------------------------------
    // Replay helpers — called by `wal_proj::replay_wal_op` only. `at_ns` is the
    // journal entry's time: the change's time, as it was live.
    // ----------------------------------------------------------------------

    /// `BucketAlloc`: the bucket opened as `kind` at `generation`, or with `kind` Bad marked bad,
    /// its live sectors and flags kept (ALLOCATION-DESIGN§1.2, §1.3).
    pub(crate) fn replay_bucket_alloc(&mut self, disk_id: DiskId, bucket_no: u32, kind: u8, generation: u32) -> Result<(), EngineError> {
        let kind = BucketKind::from_u8(kind)?;
        let table = self.bucket_alloc.entry(disk_id).or_default();
        let entry = match table.get(bucket_no) {
            Some(previous) if kind == BucketKind::Bad => {
                BucketAllocEntry::new(generation, kind, previous.flags(), previous.live_sectors())
            }
            _ => BucketAllocEntry::new(generation, kind, 0, 0),
        };
        table.insert(bucket_no, entry);
        Ok(())
    }

    /// `BucketGenBump`: the bucket freed for reuse at `new_generation`, its flags kept; a bucket
    /// the table does not hold fails with [`StorageError::UnknownBucket`].
    ///
    /// [`StorageError::UnknownBucket`]: mimisbrunnr_storage::StorageError::UnknownBucket
    pub(crate) fn replay_bucket_gen_bump(&mut self, disk_id: DiskId, bucket_no: u32, new_generation: u32) -> Result<(), EngineError> {
        let table = self.bucket_alloc.entry(disk_id).or_default();
        let flags = table.get(bucket_no).ok_or(mimisbrunnr_storage::StorageError::UnknownBucket { bucket_no })?.flags();
        table.insert(bucket_no, BucketAllocEntry::new(new_generation, BucketKind::Free, flags, 0));
        Ok(())
    }

    pub(crate) fn replay_create_object(&mut self, oid: ObjectId, created_ns: i64) -> Result<(), EngineError> {
        let raw = oid.to_u64();
        if self.object_table.get(raw).is_none() {
            self.object_table.insert(raw, live_record(created_ns));
            self.repost(oid, Derived::default())?;
        }
        let local = oid.local_seq();
        if local >= self.next_oid_local {
            self.next_oid_local = local.saturating_add(1);
        }
        Ok(())
    }

    /// Idempotently materialise an object record for `oid` if it isn't
    /// already present. Used by tests, debugging tools, and CLI affordances
    /// (`mimir create`) to mint an `ObjectId` without going through
    /// [`Engine::create_object`] (which generates a fresh local sequence).
    ///
    /// This call **does not** allocate a new LSN, **does not** emit a WAL
    /// op, and is safe to call repeatedly — if `oid` already exists, it is
    /// a no-op (the existing `created_ns` is preserved). The internal
    /// `next_oid_local` watermark advances if `oid.local_seq()` exceeds it,
    /// so subsequent `create_object()` calls don't collide.
    pub fn ensure_oid_exists(&mut self, oid: ObjectId) -> Result<(), EngineError> {
        // Use 0 as the placeholder timestamp — no real "creation" happened
        // here, this is just a materialisation of a known oid.
        self.replay_create_object(oid, 0)
    }

    pub(crate) fn replay_delete_object(&mut self, oid: ObjectId, at_ns: i64) -> Result<(), EngineError> {
        self.remove_postings(oid)?;
        self.forward_index.remove_object(oid)?;
        if let Some(rec) = self.object_table.get_mut(oid.to_u64()) {
            rec.set_state(ObjectState::Tombstoned);
            rec.state_ns = at_ns;
        }
        Ok(())
    }

    /// A record for `oid` when replay names an object its checkpoint does not hold.
    fn ensure_record(&mut self, oid: ObjectId) -> Result<(), EngineError> {
        if self.object_table.get(oid.to_u64()).is_none() {
            self.object_table.insert(oid.to_u64(), live_record(0));
            self.repost(oid, Derived::default())?;
        }
        Ok(())
    }

    pub(crate) fn replay_add_tag(&mut self, oid: ObjectId, tag: TagId, at_ns: i64) -> Result<(), EngineError> {
        self.ensure_record(oid)?;
        self.apply_add_tag(oid, tag, at_ns)?;
        Ok(())
    }

    pub(crate) fn replay_remove_tag(&mut self, oid: ObjectId, tag: TagId, at_ns: i64) -> Result<(), EngineError> {
        if self.object_table.get(oid.to_u64()).is_none() {
            return Ok(());
        }
        self.apply_remove_tag(oid, tag, at_ns)?;
        Ok(())
    }

    pub(crate) fn replay_set_attr(&mut self, oid: ObjectId, key: TagId, value: Value, at_ns: i64) -> Result<(), EngineError> {
        self.ensure_record(oid)?;
        // Replay interns in LSN order from the checkpoint's counter, so the
        // value gets the `TermId` it had (INDEX-DESIGN§1.2).
        let term_id = self.terms.intern(key, &value)?;
        self.apply_add_term(oid, term_id, at_ns)?;
        self.replace_single_value(oid, key, term_id, at_ns)?;
        Ok(())
    }

    pub(crate) fn replay_remove_attr(&mut self, oid: ObjectId, term_id: u64, at_ns: i64) -> Result<(), EngineError> {
        if self.terms.term(term_id)?.is_none() {
            return Err(mimisbrunnr_index::IndexError::UnknownTerm(term_id).into());
        }
        self.apply_remove_term(oid, term_id, at_ns)?;
        Ok(())
    }

    pub(crate) fn replay_add_relation(&mut self, oid: ObjectId, predicate: TagId, target: ObjectId, at_ns: i64) -> Result<(), EngineError> {
        self.ensure_record(oid)?;
        let term_id = self.terms.intern_relation(predicate, target)?;
        self.apply_add_term(oid, term_id, at_ns)?;
        Ok(())
    }

    pub(crate) fn replay_remove_relation(&mut self, oid: ObjectId, predicate: TagId, target: ObjectId, at_ns: i64) -> Result<(), EngineError> {
        if let Some(term_id) = self.terms.relation_term_id(predicate, target)? {
            self.apply_remove_term(oid, term_id, at_ns)?;
        }
        Ok(())
    }

    pub(crate) fn replay_write_blob(&mut self, oid: ObjectId, content_hash: [u8; 32], size: u64, at_ns: i64) -> Result<(), EngineError> {
        self.ensure_record(oid)?;
        let before = self.derived_of(oid)?;
        if let Some(rec) = self.object_table.get_mut(oid.to_u64()) {
            // TODO(BLOB1): the journaled extent's replicas.
            rec.set_extent(&ExtentLocator::default(), 0, size, size, content_hash);
            rec.modified_ns = at_ns;
        }
        self.repost(oid, before)
    }

    pub(crate) fn replay_write_inline(&mut self, oid: ObjectId, content: &[u8], content_hash: [u8; 32], at_ns: i64) -> Result<(), EngineError> {
        self.ensure_record(oid)?;
        self.apply_write_inline(oid, content, content_hash, at_ns)
    }

    // ----------------------------------------------------------------------
    // Helpers for tests / external callers (not part of the durable surface).
    // ----------------------------------------------------------------------

    /// Borrow the highest local sequence number issued so far.
    pub fn next_oid_local(&self) -> u64 {
        self.next_oid_local
    }

    /// Raise the object counter to `next`; never lowers it.
    pub(crate) fn raise_next_oid_local(&mut self, next: u64) {
        self.next_oid_local = self.next_oid_local.max(next);
    }

    /// Number of objects currently in the table (active + tombstoned).
    pub fn object_count(&self) -> usize {
        self.object_table.len()
    }

    /// Quickly probe whether a tag has at least one member object.
    pub fn tag_has_members(&self, tag: TagId) -> Result<bool, EngineError> {
        Ok(self.terms.tag_cardinality(tag)? > 0)
    }

    /// Diagnostic — total bytes the object table would occupy if flushed
    /// without overflow records.
    pub fn object_table_bytes(&self) -> usize {
        self.object_table.len() * OBJECT_RECORD_SIZE
    }
}
